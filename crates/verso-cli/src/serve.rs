use anyhow::{Context, Result};
use axum::{
    body::Bytes,
    extract::{
        rejection::JsonRejection, ws::WebSocket, DefaultBodyLimit, FromRequestParts,
        Path as AxumPath, RawPathParams, State, WebSocketUpgrade,
    },
    http::{header, request::Parts, HeaderMap, StatusCode},
    response::{IntoResponse, Json, Redirect, Response},
    routing::{get, post},
    Router,
};
use include_dir::{include_dir, Dir};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use tokio::sync::broadcast;

use crate::catalog::Stamp;
use crate::guard::{self, Guard, ServerKind, Sessions};
use crate::index;
use crate::watch::{is_store_noise, DirWatch, DirWatcher};
use verso_api::{Selection, SyncStatusState, Walk};
use verso_core::assets::{references, without_dot_segments};
use verso_core::canon;
use verso_core::http_neg::{
    accept_has, base_url, build_api_hint_comment, build_revision_hint_comment,
};
use verso_core::identity::{BodyIdentity, RejectBody, RequestIdentity};
use verso_core::objects::{self, Anchor, Contributor, Revision};
use verso_core::store::Store;

pub(crate) mod document_api;

// Set by build.rs: `ui/dist` in the repo, or `ui-dist/` in a packaged crate.
static UI_DIST: Dir<'_> = include_dir!("$VERSO_UI_DIST");

// ---------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------

/// Identifies a document in `/d/<local_id>` URLs on this server.
type LocalDocId = String;

/// Sent on a document's channel to close its WebSockets instead of being
/// passed on. Not JSON, so no real message can be mistaken for it.
const WS_CLOSE: &str = "\0close";

/// Capacity of each document's WebSocket broadcast channel.
const EVENT_CHANNEL_CAPACITY: usize = 100;

/// What [`DocRegistry::refresh`] remembers about the global index.
#[derive(Default)]
struct IndexSeen {
    reader: index::IndexReader,
    /// The index's stamp at the last read, and when that was.
    at: Option<(crate::state::Stamp, std::time::Instant)>,
    /// The entries at the last read, one per document.
    entries: Arc<Vec<index::IndexEntry>>,
    /// What was known about remotes then.
    consents: Arc<crate::consent::Consents>,
}

/// Documents that changed through the daemon's own routes or while watched,
/// for [`crate::catalog`] to read again.
#[derive(Default)]
pub(crate) struct Changes {
    ids: Mutex<HashSet<LocalDocId>>,
    notify: tokio::sync::Notify,
}

impl Changes {
    pub(crate) fn add(&self, id: &str) {
        self.ids.lock().unwrap().insert(id.to_string());
        self.notify.notify_one();
    }

    /// Wait for changes, and take the IDs of the documents they are in.
    pub(crate) async fn next(&self) -> HashSet<LocalDocId> {
        loop {
            // Dropping this future before it returns loses no IDs, only the
            // wakeup, so look before waiting too.
            let ids = std::mem::take(&mut *self.ids.lock().unwrap());
            if !ids.is_empty() {
                return ids;
            }
            self.notify.notified().await;
        }
    }
}

/// How often the daemon looks again for indexed documents that were missing.
/// Not on every request: an index can hold many thousands of dead entries.
const INDEX_RESCAN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// How long tests wait for something that must happen. Only a failure waits
/// this long, so it allows for a heavily loaded machine.
#[cfg(test)]
pub(crate) const ARRIVES: std::time::Duration = std::time::Duration::from_secs(60);

/// One served document and everything the server holds for it. Documents share
/// nothing, so a slow write or a failing sync on one never affects another.
pub(crate) struct DocRuntime {
    local_id: LocalDocId,
    /// Path within the served directory, without `.md` (`designs/auth-spec`).
    /// The stem alone when serving a single document.
    path: String,
    store: Arc<Store>,
    /// WebSocket messages about this document, sent to every client of its
    /// `/ws` route.
    tx: broadcast::Sender<String>,
    /// Serializes accept/reject operations to prevent TOCTOU races on the working copy.
    /// Accept/reject handlers must acquire `write_lock` after this lock before calling
    /// `Store::append_comment`, to maintain consistent lock ordering and prevent
    /// interleaved writes to `comments.jsonl`.
    accept_lock: tokio::sync::Mutex<()>,
    /// Serializes every code path that calls `Store::append_comment`, including
    /// `post_comment`, `post_suggestion`, and the accept/reject handlers.
    /// Always acquired after `accept_lock` (never before) to avoid deadlocks.
    write_lock: tokio::sync::Mutex<()>,
    /// Current state of the background sync task, if `--sync` was enabled.
    sync: tokio::sync::RwLock<SyncStatus>,
    /// Whether the daemon syncs it in the background. `sync` says how that
    /// went, and is still `Disabled` before the first try.
    is_background_synced: AtomicBool,
    /// Last known remote head revision ID, updated by pull polls and push responses.
    /// `None` until sync has seen the remote at least once.
    remote_head: tokio::sync::Mutex<Option<String>>,
    /// The daemon's file watch on this document, running only while a client's
    /// WebSocket is open. `None` under `verso serve`, where one server-wide
    /// watcher covers every document.
    watch: Option<Mutex<Weak<DocWatch>>>,
    /// What [`Self::watch`] uses: the registry's.
    watcher: Arc<DirWatcher>,
    /// The [`linked_paths`] of the working copy when last asked for, with a
    /// hash of the text they came from.
    linked: Mutex<Option<(u64, HashSet<String>)>>,
    /// Told of every message [`Self::broadcast`] sends. `None` under
    /// `verso serve`.
    changes: Option<Arc<Changes>>,
}

impl DocRuntime {
    fn new(local_id: LocalDocId, path: String, store: Arc<Store>) -> Self {
        DocRuntime {
            local_id,
            path,
            store,
            tx: broadcast::channel(EVENT_CHANNEL_CAPACITY).0,
            accept_lock: tokio::sync::Mutex::new(()),
            write_lock: tokio::sync::Mutex::new(()),
            sync: tokio::sync::RwLock::new(SyncStatus::Disabled { reason: None }),
            is_background_synced: AtomicBool::new(false),
            remote_head: tokio::sync::Mutex::new(None),
            watch: None,
            watcher: Arc::default(),
            linked: Mutex::new(None),
            changes: None,
        }
    }

    /// Whether the working copy has a `../` image or link to `path`, which is
    /// relative to the served directory, like [`Self::path`]. Reads the file
    /// every time, so an edit counts at once, but parses it only if it changed.
    fn links_to(&self, path: &str) -> bool {
        use std::hash::{DefaultHasher, Hash, Hasher};

        if self.store.check_working_copy_link().is_err() {
            return false;
        }
        let Ok(markdown) = std::fs::read_to_string(self.store.working_copy_path()) else {
            return false;
        };
        let mut hasher = DefaultHasher::new();
        markdown.hash(&mut hasher);
        let hash = hasher.finish();
        let mut linked = self.linked.lock().unwrap();
        if !matches!(&*linked, Some((h, _)) if *h == hash) {
            let mut dir: Vec<&str> = self.path.split('/').collect();
            dir.pop();
            *linked = Some((hash, linked_paths(&markdown, &dir)));
        }
        linked
            .as_ref()
            .is_some_and(|(_, paths)| paths.contains(path))
    }

    /// The running file watch on this document, started if there is none.
    /// It stops when the last returned handle is dropped. `None` when a
    /// server-wide watcher covers the document, or when watching fails: the
    /// page then works without live refresh.
    fn watch_while_open(self: &Arc<Self>) -> Option<Arc<DocWatch>> {
        let mut slot = self.watch.as_ref()?.lock().unwrap();
        if let Some(running) = slot.upgrade() {
            return Some(running);
        }
        match watch_docs(
            vec![WatchedDoc::new(self.clone())],
            None,
            None,
            &self.watcher,
        ) {
            Ok((task, is_complete)) => {
                let watch = Arc::new(DocWatch { task, is_complete });
                *slot = Arc::downgrade(&watch);
                Some(watch)
            }
            Err(e) => {
                eprintln!(
                    "warning: not watching {} for live refresh: {e}",
                    self.store.working_copy_path().display()
                );
                None
            }
        }
    }

    /// Send a WebSocket message to this document's clients, if any.
    fn broadcast(&self, msg: serde_json::Value) {
        let _ = self.tx.send(msg.to_string());
        if let Some(changes) = &self.changes {
            changes.add(&self.local_id);
        }
    }

    pub(crate) fn store(&self) -> &Arc<Store> {
        &self.store
    }

    /// Held while a sync is applied and announced (see [`sync_once`]).
    pub(crate) fn write_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.write_lock
    }

    /// Tell this document's clients that a sync moved `HEAD`, if it did.
    /// Returns what it did, in a line.
    pub(crate) fn announce_sync(&self, report: &crate::sync::SyncReport) -> Option<String> {
        let summary = head_change_summary(report)?;
        // The report of a fetch covers one merge, so it has at most one loser.
        let discarded = report.discarded.first();
        self.broadcast(serde_json::json!({
            "type": "sync:merged",
            "head": report.head,
            "summary": summary,
            "lwwCount": report.lww_count(),
            "lwwLoser": discarded.map(|d| &d.rev_id),
            "wholeDocument": discarded.is_some_and(|d| d.whole_document),
            "assetConflictCount": report.asset_conflict_count,
            "at": crate::time::now_iso8601(),
        }));
        Some(summary)
    }

    pub(crate) fn set_background_synced(&self, on: bool) {
        self.is_background_synced.store(on, Ordering::Relaxed);
    }

    /// Record a background sync of the daemon's for `/api/sync-status`.
    pub(crate) async fn note_sync(&self, last: &crate::sync::LastSync) {
        *self.remote_head.lock().await = last.report.remote_head.clone();
        let status = SyncStatus::after(&last.report, 0, Some(last.at.clone()), None);
        *self.sync.write().await = status;
    }

    /// Record that the daemon found the remote in the same state, at `head`.
    pub(crate) async fn note_in_sync(&self, head: Option<String>) {
        *self.remote_head.lock().await = head;
        *self.sync.write().await = SyncStatus::Idle {
            interval_millis: 0,
            last_sync_at: Some(crate::time::now_iso8601()),
            last_event: None,
        };
    }

    /// Record that a background sync of the daemon's failed, or that the
    /// remote couldn't be checked.
    pub(crate) async fn note_sync_failure(&self, is_push: bool) {
        let kind = match is_push {
            true => SyncErrorKind::Push,
            false => SyncErrorKind::Poll,
        };
        *self.sync.write().await = SyncStatus::Error {
            interval_millis: 0,
            last_sync_at: Some(crate::time::now_iso8601()),
            message: sanitize_sync_error(kind),
        };
    }

    /// URL path of this document's page.
    fn page_path(&self) -> String {
        format!("/d/{}", self.local_id)
    }
}

/// A file watch on one document. Dropping it stops the watch.
struct DocWatch {
    task: tokio::task::JoinHandle<()>,
    /// Whether it covers all the document's files.
    is_complete: Arc<AtomicBool>,
}

impl Drop for DocWatch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A subscription to one document's messages, the ones its `/ws` clients get.
/// The daemon watches the document's files for as long as this lives.
pub(crate) struct DocMessages {
    rx: broadcast::Receiver<String>,
    _watch: Arc<DocWatch>,
    /// The text and `HEAD` this subscriber knows of. `None` if they couldn't
    /// be read, or it missed messages.
    known: Option<(String, Option<String>)>,
}

pub(crate) enum DocMessage {
    Json(serde_json::Value),
    /// This subscriber fell behind, and some messages were dropped.
    Missed,
    /// The document's ID now names another file. Subscribe again.
    Replaced,
}

impl DocMessages {
    /// The next message, leaving out `doc` messages that change neither the
    /// text nor `HEAD`: the file watch sends one for any write to the store.
    pub(crate) async fn next(&mut self) -> DocMessage {
        loop {
            let json: serde_json::Value = match self.rx.recv().await {
                Ok(text) => match serde_json::from_str(&text) {
                    Ok(json) => json,
                    // `WS_CLOSE`: every other message is JSON.
                    Err(_) => return DocMessage::Replaced,
                },
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    self.known = None;
                    return DocMessage::Missed;
                }
                Err(broadcast::error::RecvError::Closed) => return DocMessage::Replaced,
            };
            if json["type"] == "doc" {
                let content = json["content"].as_str().unwrap_or_default().to_string();
                let now = Some((content, json["head"].as_str().map(str::to_string)));
                if self.known == now {
                    continue;
                }
                self.known = now;
            }
            return DocMessage::Json(json);
        }
    }
}

/// What the server was pointed at. Decides what `/` shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServeScope {
    /// One document, at `/`.
    Single,
    /// The documents in a directory passed to `verso serve <dir>`. `/` keeps
    /// the single-document content negotiation, for the default document.
    Folder,
    /// A `--workspace` tree. `/` is the document list.
    Workspace,
    /// The local daemon: the documents in the global index, wherever they
    /// are. None is the default one, and documents come and go as it runs.
    Daemon,
}

/// Every document this server knows, by local ID.
pub(crate) struct DocRegistry {
    docs: RwLock<HashMap<LocalDocId, Arc<DocRuntime>>>,
    /// The document at `/` and behind the unprefixed `/api/...` routes: the
    /// only one, or the first path alphabetically. `None` in the daemon.
    default: Option<Arc<DocRuntime>>,
    scope: ServeScope,
    /// The directory [`DocRuntime::path`]s are relative to, for a workspace.
    /// `None` elsewhere: other scopes have no tree to resolve `../` links in,
    /// though the daemon follows the ones its documents contain (see
    /// [`try_serve_referenced_file`]).
    workspace_root: Option<PathBuf>,
    /// The state of the global index when [`Self::refresh`] last read it, and
    /// when that was. Held while it runs.
    index_seen: Mutex<IndexSeen>,
    changes: Arc<Changes>,
    /// Watches documents' files in the daemon.
    watcher: Arc<DirWatcher>,
    /// Ignore indexed documents outside this directory: tests in one process
    /// share the index, and must not sync each other's documents.
    #[cfg(test)]
    only_under: Option<PathBuf>,
}

impl DocRegistry {
    /// Serve `docs`, keyed by path. Panics if there are none: callers report
    /// an empty directory as an error first.
    fn new(docs: HashMap<String, Arc<Store>>, scope: ServeScope) -> Arc<Self> {
        Self::build(docs, scope, None)
    }

    /// Serve `docs`, the documents discovered under `root`.
    fn workspace(docs: HashMap<String, Arc<Store>>, root: &Path) -> Arc<Self> {
        Self::build(docs, ServeScope::Workspace, Some(root.to_path_buf()))
    }

    fn build(
        docs: HashMap<String, Arc<Store>>,
        scope: ServeScope,
        workspace_root: Option<PathBuf>,
    ) -> Arc<Self> {
        let mut docs: Vec<(String, Arc<Store>)> = docs.into_iter().collect();
        docs.sort_by(|a, b| a.0.cmp(&b.0));

        let mut by_id: HashMap<LocalDocId, Arc<DocRuntime>> = HashMap::new();
        let mut default = None;
        for (path, store) in docs {
            let id =
                index::local_id_for_path(&store.working_copy_path(), |id| by_id.contains_key(id));
            let doc = Arc::new(DocRuntime::new(id.clone(), path, store));
            default.get_or_insert_with(|| doc.clone());
            by_id.insert(id, doc);
        }
        Arc::new(DocRegistry {
            docs: RwLock::new(by_id),
            default: Some(default.expect("DocRegistry needs at least one document")),
            scope,
            workspace_root,
            index_seen: Mutex::default(),
            changes: Arc::default(),
            watcher: Arc::default(),
            #[cfg(test)]
            only_under: None,
        })
    }

    /// An empty registry for the daemon. Fill it with [`Self::refresh`] and
    /// [`Self::register`].
    pub(crate) fn daemon() -> Arc<Self> {
        Arc::new(DocRegistry {
            docs: RwLock::new(HashMap::new()),
            default: None,
            scope: ServeScope::Daemon,
            workspace_root: None,
            index_seen: Mutex::default(),
            changes: Arc::default(),
            watcher: Arc::default(),
            #[cfg(test)]
            only_under: None,
        })
    }

    /// [`Self::daemon`], but for the documents under `dir` only.
    #[cfg(test)]
    pub(crate) fn daemon_under(dir: &Path) -> Arc<Self> {
        let mut registry = Arc::into_inner(Self::daemon()).unwrap();
        // As paths are in the index.
        registry.only_under = Some(dir.canonicalize().unwrap());
        Arc::new(registry)
    }

    /// Add the document at `index_path`, its path in the index, as `id`.
    /// A document already registered keeps its runtime (locks, open sockets).
    pub(crate) fn add_indexed(&self, id: &str, index_path: &str, store: Store) -> Arc<DocRuntime> {
        let path = daemon_doc_path(index_path);
        if let Some(doc) = self.get(id).filter(|d| d.path == path) {
            return doc;
        }
        let mut docs = self.docs.write().unwrap();
        if let Some(doc) = docs.get(id).filter(|d| d.path == path) {
            return doc.clone();
        }
        let mut doc = DocRuntime::new(id.to_string(), path, Arc::new(store));
        doc.watch = Some(Mutex::new(Weak::new()));
        doc.changes = Some(self.changes.clone());
        doc.watcher = self.watcher.clone();
        let doc = Arc::new(doc);
        // The ID now names a file somewhere else: close the old runtime's
        // sockets, so their clients reconnect to this one and refetch.
        if let Some(old) = docs.insert(id.to_string(), doc.clone()) {
            let _ = old.tx.send(WS_CLOSE.to_string());
        }
        doc
    }

    /// Add every document in the global index that isn't registered yet and
    /// still exists, so documents created by other commands show up, and drop
    /// those that are no longer in it. The index is only read again if it has
    /// changed since the last call, or that was [`INDEX_RESCAN_INTERVAL`] ago:
    /// documents that were missing then (an unmounted drive, another git
    /// branch) may be back.
    ///
    /// Reads the database, so async code must call it (and what does, such as
    /// [`Self::follow`]) under [`spawn_blocking`].
    pub(crate) fn refresh(&self) -> Result<()> {
        let mut seen = self.index_seen.lock().unwrap();
        let last = seen
            .at
            .filter(|(_, at)| at.elapsed() < INDEX_RESCAN_INTERVAL)
            .map(|(stamp, _)| stamp);
        let Some((entries, consents, stamp)) = seen
            .reader
            .read_if_changed(last)
            .context("failed to read the document index")?
        else {
            // Also without a change: whoever still had older entries may have
            // added a document back since.
            self.retain_indexed(&seen.entries);
            return Ok(());
        };
        #[cfg(test)]
        let entries: Vec<_> = match &self.only_under {
            Some(dir) => {
                let is_ours = |e: &index::IndexEntry| Path::new(&e.path).starts_with(dir);
                entries.into_iter().filter(is_ours).collect()
            }
            None => entries,
        };
        for entry in &entries {
            let id = &entry.local_id;
            let known = self
                .get(id)
                .is_some_and(|d| d.path == daemon_doc_path(&entry.path));
            if known {
                continue;
            }
            // A document that was moved or deleted stays in the index.
            if let Ok(store) = Store::open_for_file(Path::new(&entry.path)) {
                self.add_indexed(id, &entry.path, store);
            }
        }
        self.retain_indexed(&entries);
        seen.entries = Arc::new(entries);
        seen.consents = Arc::new(consents);
        seen.at = Some((stamp, std::time::Instant::now()));
        Ok(())
    }

    /// Drop the documents that aren't in `entries`: the user had them
    /// forgotten, and the file may be listed again with another ID.
    fn retain_indexed(&self, entries: &[index::IndexEntry]) {
        let ids: HashSet<&str> = entries.iter().map(|e| e.local_id.as_str()).collect();
        let mut docs = self.docs.write().unwrap();
        docs.retain(|id, doc| {
            let keep = ids.contains(id.as_str());
            if !keep {
                let _ = doc.tx.send(WS_CLOSE.to_string());
            }
            keep
        });
    }

    /// The index entries as of the last [`Self::refresh`], including those of
    /// documents that are no longer on disk.
    pub(crate) fn indexed(&self) -> Arc<Vec<index::IndexEntry>> {
        self.index_seen.lock().unwrap().entries.clone()
    }

    /// What was known about remotes at the last [`Self::refresh`].
    pub(crate) fn consents(&self) -> Arc<crate::consent::Consents> {
        self.index_seen.lock().unwrap().consents.clone()
    }

    pub(crate) fn changes(&self) -> &Arc<Changes> {
        &self.changes
    }

    pub(crate) fn watcher(&self) -> &Arc<DirWatcher> {
        &self.watcher
    }

    /// Subscribe to a daemon document's messages. Fails if there is no such
    /// document, or its files can't be watched: changes made outside the
    /// daemon would then go unreported.
    pub(crate) fn follow(&self, local_id: &str) -> Result<DocMessages> {
        let doc = self
            .lookup_blocking(local_id)
            .context("document not found")?;
        run_blocking_store(|| {
            let watch = doc
                .watch_while_open()
                .filter(|w| w.is_complete.load(Ordering::Relaxed))
                .context("the document's files can't be watched for changes")?;
            // Before reading, so a change in between is sent.
            let rx = doc.tx.subscribe();
            let read = || -> Result<_> {
                let _guard = crate::catalog::lock_briefly(&doc.store)?;
                Ok((doc.store.read_working_copy()?, doc.store.read_head()?))
            };
            Ok(DocMessages {
                rx,
                _watch: watch,
                known: read().ok(),
            })
        })
    }

    /// Register the documents at `paths` (absolute `.md` paths), recording
    /// them in the global index.
    pub(crate) fn register(&self, paths: &[PathBuf]) -> Result<Vec<RegisteredDoc>> {
        // Open them all first, so a bad path registers nothing.
        let stores = paths
            .iter()
            .map(|p| {
                let store = Store::open_for_file(p)?;
                index::ensure_working_copy(&store)?;
                Ok(store)
            })
            .collect::<Result<Vec<_>>>()?;
        let batch: Vec<(PathBuf, String)> = stores
            .iter()
            .map(|s| (s.working_copy_path(), s.stem.clone()))
            .collect();
        let entries = index::register(&batch).context("failed to update the document index")?;
        entries
            .iter()
            .map(|entry| {
                // From the index's path, whose directory is resolved: a store
                // opened through a symlinked directory would follow it to
                // another document if the link were changed.
                let store = Store::open_for_file(Path::new(&entry.path))?;
                let doc = self.add_indexed(&entry.local_id, &entry.path, store);
                Ok(RegisteredDoc {
                    local_id: doc.local_id.clone(),
                    path: entry.path.clone(),
                })
            })
            .collect()
    }

    /// The registered documents whose working copy still exists.
    pub(crate) fn registered(&self) -> Vec<RegisteredDoc> {
        self.listed()
            .iter()
            .map(|d| RegisteredDoc {
                local_id: d.local_id.clone(),
                path: d.store.working_copy_path().to_string_lossy().into_owned(),
            })
            .collect()
    }

    /// The documents to list: every one, or in the daemon, where they outlive
    /// their files, the ones still on disk.
    fn listed(&self) -> Vec<Arc<DocRuntime>> {
        let mut docs = self.list();
        if self.scope == ServeScope::Daemon {
            docs.retain(|d| d.store.working_copy_path().exists());
        }
        docs
    }

    /// [`Self::find_by_path`], but in the daemon also finding a document that
    /// was added to the index since it was last read.
    async fn find_by_path_refreshing(self: &Arc<Self>, path: &str) -> Option<Arc<DocRuntime>> {
        let found = self.find_by_path(path);
        if found.is_some() || self.scope != ServeScope::Daemon {
            return found;
        }
        let registry = self.clone();
        spawn_blocking(move || registry.refresh_or_warn()).await;
        self.find_by_path(path)
    }

    /// Serve one document.
    fn single(store: Arc<Store>) -> Arc<Self> {
        let docs = HashMap::from([(store.stem.clone(), store)]);
        Self::new(docs, ServeScope::Single)
    }

    pub(crate) fn get(&self, local_id: &str) -> Option<Arc<DocRuntime>> {
        self.docs.read().unwrap().get(local_id).cloned()
    }

    /// [`Self::get`], but in the daemon also finding a document that was added
    /// to the index since it was last read.
    async fn lookup(self: &Arc<Self>, local_id: &str) -> Option<Arc<DocRuntime>> {
        // Most requests are for a known document, and need no other thread.
        if let Some(found) = self.get(local_id) {
            return Some(found);
        }
        let (registry, id) = (self.clone(), local_id.to_string());
        spawn_blocking(move || registry.lookup_blocking(&id)).await
    }

    fn lookup_blocking(&self, local_id: &str) -> Option<Arc<DocRuntime>> {
        let found = self.get(local_id);
        if found.is_some() || self.scope != ServeScope::Daemon {
            return found;
        }
        self.refresh_or_warn();
        self.get(local_id)
    }

    pub(crate) fn refresh_or_warn(&self) {
        if let Err(e) = self.refresh() {
            eprintln!("warning: {e:#}");
        }
    }

    /// Every document, sorted by path.
    fn list(&self) -> Vec<Arc<DocRuntime>> {
        let mut docs: Vec<_> = self.docs.read().unwrap().values().cloned().collect();
        docs.sort_by(|a, b| a.path.cmp(&b.path));
        docs
    }

    /// The document at `path`, given with or without its `.md` suffix or a
    /// trailing slash.
    fn find_by_path(&self, path: &str) -> Option<Arc<DocRuntime>> {
        let path = path.trim_end_matches('/');
        let docs = self.docs.read().unwrap();
        let find = |p: &str| docs.values().find(|d| d.path == p).cloned();
        find(path).or_else(|| find(path.strip_suffix(".md")?))
    }

    fn default_doc(&self) -> Option<&Arc<DocRuntime>> {
        self.default.as_ref()
    }

    /// Whether `/` is the document list. A `--workspace` tree has no one
    /// document to stand for, unless it only has one, which leaves nothing to
    /// list.
    fn has_list_at_root(&self) -> bool {
        self.scope == ServeScope::Workspace && self.docs.read().unwrap().len() > 1
    }

    /// The document whose page is at `/`, if there is always one.
    fn doc_at_root(&self) -> Option<&Arc<DocRuntime>> {
        self.default_doc().filter(|_| !self.has_list_at_root())
    }

    /// The documents of the document list, in the daemon after a
    /// [`Self::refresh`]. None when serving a single document, which is how the
    /// UI tells there is no list to show.
    fn workspace_docs(&self) -> Result<Vec<Arc<DocRuntime>>> {
        match self.scope {
            ServeScope::Single => return Ok(Vec::new()),
            ServeScope::Daemon => self.refresh()?,
            ServeScope::Folder | ServeScope::Workspace => {}
        }
        Ok(self.listed())
    }

    fn is_default(&self, doc: &DocRuntime) -> bool {
        self.default_doc()
            .is_some_and(|d| d.local_id == doc.local_id)
    }
}

/// A document in the daemon, as its control API reports it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RegisteredDoc {
    pub(crate) local_id: String,
    /// Absolute path of the `.md` file.
    pub(crate) path: String,
}

/// [`DocRuntime::path`] for a daemon document. The daemon serves no one
/// directory, so paths are relative to the filesystem root: that keeps them
/// unique and lets `../` links between documents resolve.
fn daemon_doc_path(index_path: &str) -> String {
    let path = index_path.replace('\\', "/");
    let path = path.trim_start_matches('/');
    path.strip_suffix(".md").unwrap_or(path).to_string()
}

/// The document a request is about: the one named by `{local_id}` in the
/// route, or the default document on routes without it. An unknown ID, or no
/// default document, is 404.
struct Doc(Arc<DocRuntime>);

impl FromRequestParts<Arc<DocRegistry>> for Doc {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        registry: &Arc<DocRegistry>,
    ) -> Result<Self, Self::Rejection> {
        let params = RawPathParams::from_request_parts(parts, registry)
            .await
            .map_err(IntoResponse::into_response)?;
        let local_id = params.iter().find(|(k, _)| *k == "local_id");
        let doc = match local_id {
            Some((_, id)) => registry.lookup(id).await.ok_or_else(doc_not_found)?,
            None => registry.default_doc().cloned().ok_or_else(doc_not_found)?,
        };
        Ok(Doc(doc))
    }
}

fn doc_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({"error": "document not found"})),
    )
        .into_response()
}

/// The `{id}` of a revision, comment, or suggestion route. A struct rather
/// than a bare string because the route may also carry `{local_id}`.
#[derive(Deserialize)]
struct ItemPath {
    id: String,
}

/// Configuration for the background sync task.
pub struct SyncConfig {
    pub interval: std::time::Duration,
}

/// Snapshot of the background sync task's state, exposed via /api/sync-status.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub(crate) enum SyncStatus {
    /// Sync is not enabled (no --sync flag, no remote configured, or the
    /// remote has no doc_id).
    Disabled {
        /// Optional human-readable reason (e.g. "no remote configured").
        reason: Option<String>,
    },
    /// Sync ended, as it can't work any more. Pages show the reason.
    Stopped { reason: String },
    /// Sync is running normally.
    Idle {
        interval_millis: u64,
        last_sync_at: Option<String>,
        last_event: Option<String>,
    },
    /// Local changes were just pushed to the remote successfully.
    Synced {
        interval_millis: u64,
        last_sync_at: Option<String>,
        head: String,
    },
    /// Last poll or push failed with a transient error; sync will retry on next commit/tick.
    Error {
        interval_millis: u64,
        last_sync_at: Option<String>,
        message: String,
    },
    /// The remote has revisions that weren't brought in, as the document has
    /// uncommitted edits. The next sync after a commit brings them in.
    RemoteAhead {
        interval_millis: u64,
        last_sync_at: Option<String>,
        message: String,
    },
    /// The remote's revisions can't be merged automatically. Each sync finds
    /// this again, and changes nothing, until the user merges.
    Conflict {
        interval_millis: u64,
        last_sync_at: Option<String>,
        message: String,
    },
}

impl SyncStatus {
    /// The state a finished sync left the document in.
    fn after(
        report: &crate::sync::SyncReport,
        interval_millis: u64,
        last_sync_at: Option<String>,
        last_event: Option<String>,
    ) -> Self {
        use crate::sync::SyncState;

        let message = report.message.clone().unwrap_or_default();
        match report.state {
            SyncState::RemoteAhead => SyncStatus::RemoteAhead {
                interval_millis,
                last_sync_at,
                message,
            },
            SyncState::Conflict => SyncStatus::Conflict {
                interval_millis,
                last_sync_at,
                message,
            },
            SyncState::Synced if report.pushed => SyncStatus::Synced {
                interval_millis,
                last_sync_at,
                head: report.remote_head.clone().unwrap_or_default(),
            },
            SyncState::Synced => SyncStatus::Idle {
                interval_millis,
                last_sync_at,
                last_event,
            },
        }
    }
}

/// Saturating conversion of a Duration to millis as `u64`. Durations up to
/// ~584 million years fit; anything beyond saturates to `u64::MAX`.
fn duration_millis(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Strip any `userinfo@` section from a URL authority before it reaches a log
/// line or terminal history. Remote URLs configured as
/// `https://user:pass@host/...` would otherwise echo credentials to stderr.
/// This is a string-level scrub rather than a full URL parse so we don't pull
/// in a URL parser here and so we degrade gracefully on malformed input —
/// callers get back the original string unchanged if we can't locate an
/// authority with userinfo.
pub(crate) fn redact_url_userinfo(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let authority_start = scheme_end + 3;
    // Authority ends at the first '/', '\\', '?', or '#' — or end of string. URL
    // parsers take '\\' for '/', so what is before it is the host, not userinfo.
    let authority_end = url[authority_start..]
        .find(['/', '\\', '?', '#'])
        .map(|i| authority_start + i)
        .unwrap_or(url.len());
    let authority = &url[authority_start..authority_end];
    let Some(at_idx) = authority.rfind('@') else {
        return url.to_string();
    };
    let host_part = &authority[at_idx + 1..];
    format!(
        "{}{}{}",
        &url[..authority_start],
        host_part,
        &url[authority_end..]
    )
}

/// Which remote operation produced a sync error. Drives the sanitized
/// message surfaced on `/api/sync-status`.
#[derive(Debug, Clone, Copy)]
enum SyncErrorKind {
    Poll,
    Push,
}

/// Short, safe message for the `/api/sync-status` response. The serve endpoint
/// needs no credentials by default, so any local process can read this field —
/// never surface remote URLs, request paths, credentials, or chained context
/// from `anyhow` / `reqwest` here. The full error is already logged via
/// `eprintln!` on the server. An enum (rather than a `&str` kind) ensures no
/// future caller can accidentally inject a caller-supplied string into the
/// response body.
fn sanitize_sync_error(kind: SyncErrorKind) -> String {
    match kind {
        SyncErrorKind::Poll => "sync poll failed".to_string(),
        SyncErrorKind::Push => "sync push failed".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Workspace discovery
// ---------------------------------------------------------------------------

/// Find a verso store in a directory by looking for .verso.<stem>/ directories.
pub(crate) fn find_store_in_dir(dir: &Path) -> Result<Store> {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_prefix(".verso.") {
                if !stem.is_empty() && entry.path().is_dir() {
                    let md_file = dir.join(format!("{}.md", stem));
                    if let Ok(store) = Store::open_for_file(&md_file) {
                        return Ok(store);
                    }
                }
            }
        }
    }
    anyhow::bail!(
        "no verso document found in {} (run `verso new <file.md>` to create one)",
        dir.display()
    )
}

/// Discover all verso documents under a root directory.
/// Returns a map of relative paths (e.g., "designs/auth-spec") to their Store.
fn discover_workspace(root: &Path) -> Result<HashMap<String, Arc<Store>>> {
    let mut docs = HashMap::new();
    discover_recursive(root, root, &mut docs, true)?;
    Ok(docs)
}

/// Discover the verso documents directly in `dir` (no subdirectories).
/// Keys are document stems, as for root-level documents in a workspace.
pub(crate) fn discover_folder(dir: &Path) -> Result<HashMap<String, Arc<Store>>> {
    let mut docs = HashMap::new();
    discover_recursive(dir, dir, &mut docs, false)?;
    Ok(docs)
}

/// Hidden directories and common non-doc directories, which a workspace leaves
/// out: no documents are looked for in them, and [`serve_file_in_tree`]
/// doesn't take them, or anything in them, for an assets directory.
pub(crate) fn is_skipped_dir(name: &str) -> bool {
    name.starts_with('.') || name == "node_modules" || name == "target"
}

fn discover_recursive(
    root: &Path,
    dir: &Path,
    docs: &mut HashMap<String, Arc<Store>>,
    recurse: bool,
) -> Result<()> {
    // Collect ALL .verso.<stem>/ stores in this directory (multiple docs per dir
    // are allowed in the per-file model). Continue recursing into subdirectories
    // even when stores are found here — a workspace root may contain both docs
    // and subdirectories with more docs.
    let mut subdirs: Vec<PathBuf> = Vec::new();

    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();

            if let Some(stem) = name.strip_prefix(".verso.") {
                if !stem.is_empty() && path.is_dir() {
                    let md_file = dir.join(format!("{}.md", stem));
                    if let Ok(store) = Store::open_for_file(&md_file) {
                        let rel = dir
                            .strip_prefix(root)
                            .unwrap_or(dir)
                            .to_string_lossy()
                            .replace('\\', "/");
                        // Use "<dir>/<stem>" as key so multiple docs per dir are distinct
                        let key = if rel.is_empty() {
                            stem.to_string()
                        } else {
                            format!("{}/{}", rel, stem)
                        };
                        docs.insert(key, Arc::new(store));
                    }
                }
            } else if recurse && path.is_dir() && !is_skipped_dir(&name) {
                subdirs.push(path);
            }
        }
    }

    for subdir in subdirs {
        discover_recursive(root, &subdir, docs, true)?;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

/// The API of one document, relative to its `/api` prefix. Handlers find the
/// document with [`Doc`].
fn doc_routes() -> Router<Arc<DocRegistry>> {
    Router::new()
        .route(
            "/doc",
            get(get_doc)
                .post(post_doc)
                .layer(DefaultBodyLimit::max(DOC_SAVE_BODY_LIMIT)),
        )
        .route("/doc/edits", post(post_doc_edits))
        .route("/revisions", get(get_revisions))
        .route("/revisions/{id}", get(get_revision))
        .route("/contributors", get(get_contributors))
        .route("/comments", get(get_comments).post(post_comment))
        .route("/comments/{id}/resolve", post(resolve_comment))
        .route("/suggestions", get(get_suggestions).post(post_suggestion))
        .route("/suggestions/{id}/accept", post(accept_suggestion))
        .route("/suggestions/{id}/reject", post(reject_suggestion))
        .route("/push", post(post_push))
        .route("/share", get(get_share))
        .route("/sync-status", get(get_sync_status))
        .route("/ws", get(ws_handler))
}

/// Every route but `/auth` and `/graphql`, with no access checks: serve it through
/// [`guard::protect`].
pub(crate) fn build_router(registry: Arc<DocRegistry>) -> Router {
    Router::new()
        .route("/health", get(get_health))
        // The default document
        .nest("/api", doc_routes())
        // Any document, under the same paths as the hosted server
        .nest("/d/{local_id}/api", doc_routes())
        .route("/api/workspace", get(get_workspace))
        // Document assets (must come before SPA fallback)
        .route("/assets/{*path}", get(serve_asset))
        // Document pages, and the files their relative links reach
        .route("/d/{local_id}", get(serve_doc_page))
        .route("/d/{local_id}/", get(serve_doc_page))
        .route("/d/{local_id}/{*rest}", get(serve_doc_subpath))
        .fallback(get(serve_spa))
        .with_state(registry)
}

/// [`build_router`], with the document API at `/graphql`. The daemon has that along
/// with its own (see [`crate::graphql`]).
fn build_serve_router(registry: Arc<DocRegistry>) -> Router {
    build_router(registry.clone()).merge(document_api::router(registry))
}

/// `GET /health`: which kind of verso server this is, so `verso open` can tell
/// what holds the daemon's port.
async fn get_health(State(registry): State<Arc<DocRegistry>>) -> Json<serde_json::Value> {
    let kind = match registry.scope {
        ServeScope::Daemon => ServerKind::Daemon,
        _ => ServerKind::Serve,
    };
    Json(serde_json::json!({"status": "ok", "kind": kind.name()}))
}

// ---------------------------------------------------------------------------
// Store resolution
// ---------------------------------------------------------------------------

/// Open a verso store from `path`.
///
/// If the path has a `.md` extension or is a regular file, it is treated as
/// a document file and opened with [`Store::open_for_file`]. Otherwise the
/// path is treated as a directory and [`find_store_in_dir`] is used to locate
/// a store within it.
fn open_store_at_path(path: &Path) -> Result<Store> {
    if looks_like_doc_file(path) {
        Store::open_for_file(path)
    } else {
        find_store_in_dir(path)
    }
}

/// Whether `verso serve <path>` names a document file rather than a directory.
pub(crate) fn looks_like_doc_file(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "md") || path.is_file()
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Maximum offset from the requested port to scan. The server tries
/// `requested ..= requested + PORT_SCAN_RANGE` (11 attempts total).
const PORT_SCAN_RANGE: u16 = 10;

async fn find_listener(port: u16, strict_port: bool) -> Result<tokio::net::TcpListener> {
    find_listener_with_range(port, strict_port, PORT_SCAN_RANGE).await
}

async fn find_listener_with_range(
    port: u16,
    strict_port: bool,
    scan_range: u16,
) -> Result<tokio::net::TcpListener> {
    if strict_port {
        return tokio::net::TcpListener::bind(format!("127.0.0.1:{}", port))
            .await
            .with_context(|| format!("failed to bind port {} (--strict-port is set)", port));
    }
    let mut candidate = port;
    loop {
        match tokio::net::TcpListener::bind(format!("127.0.0.1:{}", candidate)).await {
            Ok(l) => return Ok(l),
            Err(e)
                if e.kind() == std::io::ErrorKind::AddrInUse
                    && candidate < port.saturating_add(scan_range) =>
            {
                candidate += 1;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                anyhow::bail!(
                    "all ports {}-{} are in use; choose a different --port",
                    port,
                    candidate
                );
            }
            Err(e) => {
                return Err(e).with_context(|| format!("failed to bind port {}", candidate));
            }
        }
    }
}

/// Who may use a `verso serve`, besides pages it served itself.
pub struct Access {
    /// Require a token or a browser session (`--auth`).
    pub auth: bool,
    /// Origins of other pages that may make requests (`--allow-origin`).
    pub allow_origins: Vec<String>,
}

/// `verso serve`. Leaves the global index alone: that lists the documents the
/// daemon serves, and test and one-off runs shouldn't add to it.
pub async fn start(
    port: u16,
    strict_port: bool,
    no_open: bool,
    dir: Option<PathBuf>,
    workspace: Option<PathBuf>,
    sync_config: Option<SyncConfig>,
    access: Access,
) -> Result<()> {
    let registry = if let Some(ws_root) = workspace {
        let ws_root = std::fs::canonicalize(&ws_root)
            .with_context(|| format!("workspace directory not found: {}", ws_root.display()))?;

        let docs = discover_workspace(&ws_root)?;
        if docs.is_empty() {
            anyhow::bail!(
                "no verso documents found under workspace: {}",
                ws_root.display()
            );
        }

        eprintln!(
            "workspace: {} documents found under {}",
            docs.len(),
            ws_root.display()
        );
        for key in docs.keys() {
            eprintln!("  • {}", key);
        }

        DocRegistry::workspace(docs, &ws_root)
    } else {
        let path = dir.unwrap_or_else(|| std::env::current_dir().unwrap());
        // A directory holding several documents serves all of them, so the
        // UI can list them, rather than silently picking one.
        let folder_docs = if looks_like_doc_file(&path) {
            HashMap::new()
        } else {
            discover_folder(&path)?
        };
        if folder_docs.len() > 1 {
            let mut keys: Vec<&String> = folder_docs.keys().collect();
            keys.sort();
            eprintln!(
                "{} documents in {}: {}",
                keys.len(),
                path.display(),
                keys.iter()
                    .map(|k| format!("{k}.md"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            DocRegistry::new(folder_docs, ServeScope::Folder)
        } else {
            DocRegistry::single(Arc::new(open_store_at_path(&path)?))
        }
    };

    // When --sync is enabled, also sync after each local commit, to push it.
    // The watcher signals this channel when HEAD changes; the sync task
    // debounces.
    let (head_changed_tx, head_changed_rx) = tokio::sync::mpsc::channel::<()>(16);
    let watcher_push_tx = sync_config.as_ref().map(|_| head_changed_tx.clone());

    start_watcher(&registry, watcher_push_tx)?;

    if let Some(cfg) = sync_config {
        if let Some(doc) = registry.default_doc() {
            start_sync_task(doc, cfg, head_changed_rx, head_changed_tx).await;
        }
    }

    let listener = find_listener(port, strict_port).await?;

    let bound_port = listener.local_addr()?.port();

    let mut url = format!("http://localhost:{bound_port}");
    let mut sessions = None;
    if access.auth {
        let token = guard::random_secret()?;
        let auth = Sessions::new(&token, bound_port);
        // No time limit: nothing can mint another.
        url = format!("{url}/auth?nonce={}", auth.mint_nonce(None)?);
        sessions = Some((token, Arc::new(auth)));
    }
    let app = guard::protect(
        build_serve_router(registry),
        Guard {
            kind: ServerKind::Serve,
            port: bound_port,
            allow_origins: access.allow_origins,
            sessions: sessions.as_ref().map(|(_, auth)| auth.clone()),
        },
    );

    if bound_port != port {
        eprintln!("⚠ Port {port} in use, using {bound_port} instead. Open {url}");
        // In the background: whatever holds the port may be slow to answer.
        tokio::spawn(async move {
            if crate::daemon::probe_port(port).await == crate::daemon::PortHolder::Daemon {
                eprintln!(
                    "  The verso daemon is on port {port}. `verso open` shows documents there; \
                     pass --port to choose this server's port."
                );
            }
        });
    } else {
        eprintln!("verso serve → {url}");
    }
    if let Some((token, _)) = &sessions {
        eprintln!("  The link works once. Scripts can send `Authorization: Bearer {token}`.");
    }

    if !no_open {
        let _ = open::that(&url);
    }

    axum::serve(listener, app).await.context("server error")
}

// ---------------------------------------------------------------------------
// REST API types
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct DocResponse {
    /// The document's ID in `/d/<local_id>` URLs on this server.
    local_id: LocalDocId,
    /// Path within the served directory, without `.md`. The UI resolves the
    /// document's `../` links against it.
    path: String,
    content: String,
    head: Option<String>,
    filename: String,
    title: String,
    /// The author configured on this machine (see [`find_author`]), if any.
    /// Writes through this server are attributed to it, or to the request's
    /// agent acting for it, regardless of any name and email the request
    /// carries, in `X-Contributor-*` headers or in the body, so the UI uses it
    /// instead of asking who the user is.
    author: Option<DocAuthor>,
}

#[derive(Debug, Clone, Serialize)]
struct DocAuthor {
    /// Contributor ID the person's writes are recorded under, as
    /// `resolve_author` computes it.
    id: String,
    name: String,
    email: String,
    /// Where the name and email are configured.
    source: crate::ops::AuthorSource,
    /// `source` for people: a file, the environment variables or `git config`.
    source_name: String,
    /// The document's config, relative to its directory. An `[author]` there
    /// comes before every other source.
    document_config: String,
}

#[derive(Serialize)]
struct RevisionResponse {
    rev_id: String,
    parents: Vec<String>,
    contributor: String,
    message: Option<String>,
    created_at: String,
    content_hash: String,
}

impl From<Revision> for RevisionResponse {
    fn from(rev: Revision) -> Self {
        RevisionResponse {
            rev_id: rev.rev_id,
            parents: rev.parents,
            contributor: rev.contributor,
            message: rev.message,
            created_at: rev.created_at,
            content_hash: rev.content_hash,
        }
    }
}

#[derive(Serialize)]
struct RevisionDetailResponse {
    #[serde(flatten)]
    revision: RevisionResponse,
    content: String,
}

/// The answer of `GET /api/revisions/{id}`.
#[derive(Serialize)]
struct RevisionApiResponse {
    #[serde(flatten)]
    detail: RevisionDetailResponse,
    /// That the address of an asset can name this revision with `?rev=` on this
    /// server. The web page asks for a revision's own images only if this is
    /// true: a server that doesn't know `rev` there sends the latest file, and
    /// nothing in that answer tells.
    assets_by_rev: bool,
}

/// The JSON answer at a document's address that names a revision (`?rev=`). It
/// has no `head` and no `author`, as [`DocResponse`] does: those are about the
/// document now, and could be taken for the revision's.
#[derive(Serialize)]
struct NamedRevisionResponse {
    local_id: LocalDocId,
    path: String,
    filename: String,
    title: String,
    #[serde(flatten)]
    revision: RevisionDetailResponse,
}

#[derive(Deserialize)]
struct CreateCommentRequest {
    body: String,
    anchor: Option<serde_json::Value>,
    thread_id: Option<String>,
    parent_comment_id: Option<String>,
    from_rev: Option<String>,
    /// Client-chosen creation time, reused across retries of one draft so a
    /// retry hashes to the same id. See [`crate::time::resolve_created_at`].
    created_at: Option<String>,
    #[serde(flatten)]
    identity: BodyIdentity,
}

#[derive(Deserialize)]
struct CreateSuggestionRequest {
    replacement: String,
    anchor: serde_json::Value,
    from_rev: Option<String>,
    /// See [`CreateCommentRequest::created_at`].
    created_at: Option<String>,
    #[serde(flatten)]
    identity: BodyIdentity,
}

/// Request body limit for full-document saves. A save can carry the document
/// three times (`content`, `base_content`, `overwrite_disk`), which axum's
/// 2 MiB default for JSON bodies would cap at well under 1 MiB of Markdown.
const DOC_SAVE_BODY_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Deserialize)]
struct CommitDocRequest {
    content: String,
    /// Revision the client's content was loaded from. When HEAD has moved
    /// since, the save is merged into HEAD instead of overwriting it.
    base_rev: Option<String>,
    /// The document text the client's edit started from (what `GET /api/doc`
    /// or a `doc` event served). When the working copy on disk no longer
    /// matches it, the file was changed outside the editor: the save merges
    /// those changes in, or is refused with 409 if they overlap. Absent, the
    /// save doesn't check and overwrites the working copy.
    base_content: Option<String>,
    /// The file content a conflict reported, when the user chose to save over
    /// it ("Overwrite"). If the working copy is still this, the save replaces
    /// it rather than merging with it; `base_content` stays what the edit
    /// started from.
    overwrite_disk: Option<String>,
    message: Option<String>,
    #[serde(flatten)]
    identity: BodyIdentity,
}

#[derive(Serialize)]
struct CommitDocResponse {
    rev_id: String,
    content_hash: String,
    /// HEAD content after the commit.
    content: String,
    merge: Option<verso_core::save::MergeSummary>,
    /// Whether changes made to the file on disk since the client loaded it
    /// were merged into the save (see [`CommitDocRequest::base_content`]).
    disk_merged: bool,
    /// The revision holding exactly the text the client sent, when that
    /// isn't `rev_id` (a merge, or a retry of a save already applied). The
    /// client's next save names it as `base_rev`.
    client_rev: Option<String>,
}

#[derive(Deserialize)]
struct DocEditsRequest {
    base_rev: String,
    message: Option<String>,
    #[serde(flatten)]
    identity: BodyIdentity,
    edits: Vec<verso_core::edit::Edit>,
}

#[derive(Serialize)]
struct DocEditsResponse {
    rev_id: String,
    content_hash: String,
    content: String,
    rejected: Vec<verso_core::edit::Rejection>,
}

#[derive(Serialize)]
struct WorkspaceDocEntry {
    /// The document's ID in `/d/<local_id>` URLs on this server.
    local_id: LocalDocId,
    path: String,
    title: String,
    filename: String,
    /// Whether this is the default document, the one the unprefixed routes
    /// (`/api/doc`, `/api/suggestions`, ...) serve.
    default: bool,
}

// ---------------------------------------------------------------------------
// REST handlers — document
// ---------------------------------------------------------------------------

async fn get_doc(Doc(doc): Doc) -> impl IntoResponse {
    match build_doc_response(&doc) {
        Err(e) => AppError(e).into_response(),
        Ok(doc) => {
            let head = doc.head.clone();
            let mut resp = Json(doc).into_response();
            if let Some(rev_id) = head {
                if let Ok(hv) = format!("\"{}\"", rev_id).parse() {
                    resp.headers_mut().insert(header::ETAG, hv);
                }
            }
            resp
        }
    }
}

/// The identity a REST write was sent with (`X-Contributor-*` headers >
/// request body fields), or a 400 for a malformed agent name or email. Handlers call
/// this first, so such a request fails whatever else it would do.
fn request_identity(headers: &HeaderMap, body: &BodyIdentity) -> Result<WriteIdentity, AppError> {
    let request = verso_core::identity::request_identity(headers, body)
        .map_err(|e| BadRequestError(format!("{e:#}")))?;
    let shown_author = headers
        .get(SHOWN_AUTHOR_HEADER)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).trim().to_string());
    Ok(WriteIdentity {
        request,
        shown_author,
    })
}

/// The ID of the configured author that the page shows, or `none`. See
/// [`resolve_author`].
const SHOWN_AUTHOR_HEADER: &str = "x-verso-shown-author";

/// What a REST write says about who it is by.
struct WriteIdentity {
    request: RequestIdentity,
    /// The value of [`SHOWN_AUTHOR_HEADER`], if it was sent.
    shown_author: Option<String>,
}

/// The author configured now is not the one the page showed when it sent a
/// write. Maps to `409 Conflict`, with the author for the page to show.
#[derive(Debug)]
struct AuthorChangedError(DocAuthor);

impl std::fmt::Display for AuthorChangedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let DocAuthor { name, email, .. } = &self.0;
        write!(
            f,
            "the author is now {name} <{email}>; nothing was recorded"
        )
    }
}

impl std::error::Error for AuthorChangedError {}

/// Resolve the contributor for a REST write (see [`resolve_author`]) and
/// register it if new. Returns the contributor ID.
fn resolve_and_register_author(store: &Store, identity: &WriteIdentity) -> Result<String> {
    let author = resolve_author(store, identity)?;
    register_author(store, &author)?;
    Ok(author.contributor.id)
}

/// Who a REST write is recorded as.
struct WriteAuthor {
    contributor: Contributor,
    /// Whether the name and email are configured on this machine, rather than
    /// from the request.
    is_configured: bool,
}

/// The author configured for `store`'s document, as the CLI finds it, and where.
/// Writes nothing, so that reading a page can't change the document's config.
///
/// A missing config.toml names no author. One that can't be read may name one,
/// so it is an error rather than a write under someone else's name. So is a
/// user config that can't be read.
fn find_author(store: &Store) -> Result<Option<(String, String, crate::ops::AuthorSource)>> {
    let config_author = match store.read_config() {
        Ok(config) => config.author,
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            None
        }
        Err(e) => return Err(e),
    };
    // Unit tests must not depend on the developer's environment and git config.
    // `tests/browser_author.rs` covers those sources.
    if cfg!(test) && config_author.is_none() {
        return Ok(None);
    }
    crate::ops::find_author_identity(store, config_author)
}

/// Resolve the contributor for a REST write without registering it. The
/// configured author overrides the request's name and email; the request's agent
/// is added to it. This server's own `VERSO_AGENT` isn't (CLI reference §8.1).
///
/// Fails with [`AuthorChangedError`] if the request says that the page showed
/// another configured author, or none.
fn resolve_author(store: &Store, identity: &WriteIdentity) -> Result<WriteAuthor> {
    use verso_core::identity::{contributor_for, resolve_contributor};
    let WriteIdentity {
        request,
        shown_author,
    } = identity;
    let configured = find_author(store)?.map(|found| doc_author(store, found));
    if let (Some(author), Some(shown)) = (&configured, shown_author) {
        if author.id != *shown {
            return Err(AuthorChangedError(author.clone()).into());
        }
    }
    let is_configured = configured.is_some();
    let contributor = match configured {
        Some(author) => contributor_for(author.name, author.email, request.agent.clone()),
        None => resolve_contributor(request, None),
    };
    Ok(WriteAuthor {
        contributor,
        is_configured,
    })
}

/// What [`find_author`] found, for the UI.
fn doc_author(
    store: &Store,
    (name, email, source): (String, String, crate::ops::AuthorSource),
) -> DocAuthor {
    let person = verso_core::identity::contributor_for(name, email, None);
    let document_config = format!(".verso.{}/config.toml", store.stem);
    let user_config = crate::home::state_display("config.toml");
    DocAuthor {
        id: person.id,
        name: person.name,
        email: person.email,
        source_name: source.display(&document_config, &user_config),
        source,
        document_config,
    }
}

/// Revision message for a web save with no message. Keep in step with the
/// commit-message placeholder in `ui/src/components/TopBar.svelte`.
const DEFAULT_COMMIT_MESSAGE: &str = "edit";

/// The revision message for a web save: the client's message trimmed, or
/// [`DEFAULT_COMMIT_MESSAGE`] when it sent none or only whitespace.
fn commit_message(message: Option<&str>) -> &str {
    message
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or(DEFAULT_COMMIT_MESSAGE)
}

/// Register `author` in `contributors.jsonl` if it isn't there yet, or restore
/// an `agent` that an older tool dropped from its record. A configured author's
/// name and email are also updated, as the CLI does; those in a request are only
/// what someone entered in a browser, so they don't rename a known contributor.
/// Reserved identities such as `anonymous` are skipped: servers reject a push
/// that has a record for one (spec §5.5).
fn register_author(store: &Store, author: &WriteAuthor) -> Result<()> {
    if author.is_configured {
        return crate::ops::register_contributor(store, author.contributor.clone()).map(drop);
    }
    let author = &author.contributor;
    if objects::is_reserved_contributor(&author.id) {
        return Ok(());
    }
    let contributors = store.read_contributors()?;
    match contributors.iter().find(|c| c.id == author.id) {
        None => store.append_contributor(author)?,
        Some(known) => {
            let merged = known.clone().merged_with(author);
            if merged != *known {
                store.append_contributor(&merged)?;
            }
        }
    }
    Ok(())
}

/// Commit `canonical` as a new revision whose parent is `head_rev`, update
/// the working copy, and re-anchor comments and suggestions. The revision
/// records the same assets `verso commit` would. Returns the new revision ID.
/// `seen` is as for [`make_head`].
fn commit_on_head(
    store: &Store,
    head_rev: &Revision,
    canonical: &str,
    content_hash: &str,
    contributor_id: String,
    message: &str,
    seen: Option<&str>,
) -> Result<String> {
    let rev = store_revision_on(
        store,
        head_rev,
        canonical,
        content_hash,
        contributor_id,
        message,
    )?;
    make_head(store, &rev.rev_id, canonical, seen)?;
    Ok(rev.rev_id)
}

/// Write the working copy, move HEAD to `rev_id` (whose content is
/// `canonical`), and re-anchor comments and suggestions. If the file no longer
/// holds `seen`, the text it was read as (`None`: no file), nothing is changed
/// and this fails with `WorkingCopyChanged`.
fn make_head(store: &Store, rev_id: &str, canonical: &str, seen: Option<&str>) -> Result<()> {
    let old_head = store.read_head()?;
    crate::ops::replace_working_copy(store, seen, canonical)?;
    store.write_head(rev_id)?;
    crate::cli::reanchor_comments(store, old_head.as_deref(), (rev_id, canonical), true)
}

/// The bytes of `text` that replacing `at` with `replacement` changes, leaving out what
/// the two begin or end with alike. That can be done in two ways: in deleting one of
/// two equal paragraphs, either could be the one that is gone. Both are returned.
fn changed_ranges(text: &str, at: Range<usize>, replacement: &str) -> Vec<Range<usize>> {
    let (old, new) = (&text.as_bytes()[at.clone()], replacement.as_bytes());
    if old == new {
        return Vec::new();
    }
    let shorter = old.len().min(new.len());
    let same =
        |pairs: &mut dyn Iterator<Item = (&u8, &u8)>| pairs.take_while(|(a, b)| a == b).count();
    let before = same(&mut old.iter().zip(new));
    let after = same(&mut old.iter().rev().zip(new.iter().rev()));
    vec![
        at.start + before..at.end - after.min(shorter - before),
        at.start + before.min(shorter - after)..at.end - after,
    ]
}

/// Re-anchor `records`, made on a working copy that differed from HEAD `head`, in
/// `canonical`, HEAD's text that has just replaced it. `working` is that copy, with the
/// ranges of it that were changed to get there.
fn reanchor_from_working_copy(
    store: &Store,
    records: Vec<serde_json::Value>,
    (working, changed): (&str, &[Range<usize>]),
    canonical: &str,
    head: &str,
) -> Result<()> {
    use verso_core::reanchor::{anchor_fits, AnchoredText};
    // A suggestion on a copy of a paragraph must not move to the original when the
    // copy is removed. Nor may it stay where it is, if that has the original now.
    let from_working = AnchoredText::new(canonical, "", Some(working));
    let is_gone = |record: &serde_json::Value| {
        record["type"] == "suggestion"
            && record["status"] == "pending"
            && serde_json::from_value::<Anchor>(record["anchor"].clone()).is_ok_and(|anchor| {
                let at = verso_core::edit::usv_range_to_bytes(working, anchor.start, anchor.end);
                let is_changed = at.is_some_and(|(start, end)| {
                    changed.iter().any(|c| c.start < end && start < c.end)
                });
                anchor_fits(working, &anchor)
                    && (is_changed
                        || (!anchor_fits(canonical, &anchor)
                            && !matches!(from_working.locate(&anchor), Ok(Some(_)))))
            })
    };
    let (gone, mut records): (Vec<_>, Vec<_>) = records.into_iter().partition(is_gone);
    for mut record in gone {
        record["anchor_state"] = "stale".into();
        store.append_comment(&verso_core::annotations::to_storage_json(&record))?;
    }
    // Their anchors name `head` but point into other text: clear the
    // revision so re-anchoring doesn't skip them as already anchored there.
    for record in &mut records {
        record["anchor"]["rev"] = serde_json::Value::String(String::new());
    }
    for (mut updated, _) in verso_core::reanchor::reanchor_all_comments(&records, canonical, head) {
        // What is orphaned or stale keeps the anchor it had, cleared revision
        // included: give it back.
        if updated["anchor"]["rev"] == "" {
            updated["anchor"]["rev"] = head.into();
        }
        store.append_comment(&verso_core::annotations::to_storage_json(&updated))?;
    }
    Ok(())
}

/// Store `canonical` as a new revision whose parent is `parent`, recording
/// the assets `verso commit` would. HEAD and the working copy are untouched.
fn store_revision_on(
    store: &Store,
    parent: &Revision,
    canonical: &str,
    content_hash: &str,
    contributor_id: String,
    message: &str,
) -> Result<Revision> {
    let head_rev = parent;
    let now = crate::time::now_iso8601();
    let head = head_rev.rev_id.clone();
    let assets = crate::cli::commit_assets(store, canonical, &head_rev.assets)?;

    let rev_id = Revision::compute_id(
        std::slice::from_ref(&head),
        &contributor_id,
        Some(message),
        content_hash,
        &assets,
    );
    let rev = Revision {
        rev_id: rev_id.clone(),
        parents: vec![head],
        contributor: contributor_id,
        message: Some(message.to_string()),
        content_hash: content_hash.to_string(),
        assets,
        created_at: now,
        session: None,
    };

    store.store_object(content_hash, canonical.as_bytes())?;
    store.store_revision(&rev)?;
    Ok(rev)
}

/// Message of the revision that merges changes made to the file on disk into
/// a save (see `post_doc`).
const DISK_MERGE_MESSAGE: &str = "merge changes made on disk";

/// A revision in HEAD's history that holds exactly this save: parent
/// `base_rev`, and the same contributor, message and content. A retried
/// save whose first response was lost finds what the first attempt
/// committed, whether as a plain revision, a disk merge's client revision or
/// a stale save's R. The walk stops at `base_rev`.
fn find_saved_revision(
    store: &Store,
    head: &str,
    base_rev: &str,
    content_hash: &str,
    contributor: &str,
    message: &str,
) -> Option<String> {
    const MAX_VISITED: usize = 10_000;
    let mut stack = vec![head.to_string()];
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = stack.pop() {
        if id == base_rev || seen.len() >= MAX_VISITED || !seen.insert(id.clone()) {
            continue;
        }
        let Ok(rev) = store.read_revision(&id) else {
            continue;
        };
        if rev.parents == [base_rev]
            && rev.content_hash == content_hash
            && rev.contributor == contributor
            && rev.message.as_deref() == Some(message)
        {
            return Some(id);
        }
        stack.extend(rev.parents);
    }
    None
}

/// Commit a save whose `base_rev` is not HEAD as client revision R plus a
/// merge M of HEAD and R (see `verso_core::save`), built exactly as
/// `verso merge` would build it. M becomes HEAD and the working copy.
/// `seen` is as for [`make_head`].
#[allow(clippy::too_many_arguments)]
fn commit_merge_save(
    store: &Store,
    head_rev: &Revision,
    base_rev: &str,
    canonical: &str,
    content_hash: &str,
    author: &WriteAuthor,
    message: &str,
    seen: Option<&str>,
) -> Result<PostDocOutcome> {
    // Nothing is written (not even the contributor) until the save is known
    // to commit. `base_rev` is client input and becomes a file name.
    if !verso_core::store::is_valid_object_name(base_rev) {
        return Ok(PostDocOutcome::UnknownBase);
    }
    let Ok(base) = store.read_revision(base_rev) else {
        return Ok(PostDocOutcome::UnknownBase);
    };
    if base.content_hash == content_hash {
        return Ok(PostDocOutcome::NoChanges);
    }
    let Some(merge_base_id) = verso_core::graph::merge_base_with(
        &head_rev.rev_id,
        base_rev,
        verso_core::graph::store_parents(store),
    )?
    else {
        return Ok(PostDocOutcome::UnknownBase);
    };
    let merge_base = store.read_revision(&merge_base_id)?;
    let merge_base_content = String::from_utf8(store.read_object(&merge_base.content_hash)?)
        .context("merge base content is not valid UTF-8")?;
    let head_content = String::from_utf8(store.read_object(&head_rev.content_hash)?)
        .context("HEAD content is not valid UTF-8")?;

    let auto_resolve = store.read_config()?.merge.auto_resolve;
    let merge = |created_at: &str| {
        verso_core::save::merge_save(
            verso_core::save::RevisionContent {
                rev: &merge_base,
                content: &merge_base_content,
            },
            verso_core::save::RevisionContent {
                rev: head_rev,
                content: &head_content,
            },
            &verso_core::save::ClientSave {
                base_rev,
                canonical,
                content_hash,
                contributor: &author.contributor.id,
                message,
                created_at,
            },
            &base.assets,
            auto_resolve,
        )
    };
    let mut out = merge(&crate::time::now_iso8601());
    // R already exists: the same contributor saved this content with this
    // message on this base before (revision IDs don't cover `created_at`).
    if let Ok(existing) = store.read_revision(&out.client_rev.rev_id) {
        // Already in HEAD's history (usually a retry after a lost response):
        // merging it again would leave HEAD's content unchanged.
        if verso_core::graph::is_ancestor_with(
            &out.client_rev.rev_id,
            &head_rev.rev_id,
            verso_core::graph::store_parents(store),
        )? {
            return Ok(PostDocOutcome::NoChanges);
        }
        // Stored but not reachable from HEAD (e.g. an earlier save that failed
        // after writing R): finish the merge, keeping R's stored timestamp so
        // it stays the same revision.
        out = merge(&existing.created_at);
    }

    register_author(store, author)?;
    store.store_object(content_hash, canonical.as_bytes())?;
    store.store_revision(&out.client_rev)?;
    store.store_object(&out.merge_rev.content_hash, out.merged_content.as_bytes())?;
    store.store_revision(&out.merge_rev)?;
    make_head(store, &out.merge_rev.rev_id, &out.merged_content, seen)?;

    let merge = Some(out.summary());
    Ok(PostDocOutcome::Committed(CommitDocResponse {
        rev_id: out.merge_rev.rev_id,
        content_hash: out.merge_rev.content_hash,
        content: out.merged_content,
        merge,
        disk_merged: false,
        client_rev: Some(out.client_rev.rev_id),
    }))
}

/// Times a write starts over when the file changes under it before reporting
/// a conflict.
const DISK_RACE_RETRIES: usize = 3;

/// Pause before each of those retries. A program that empties the file and
/// then fills it is likely done by then, rather than read half-written.
const DISK_RACE_PAUSE: std::time::Duration = std::time::Duration::from_millis(30);

/// Run `attempt`, starting over while it fails because another program
/// changed the working copy between its read and its write. Each attempt must
/// read the file afresh, so it takes in the newer text. Returns the last
/// `WorkingCopyChanged` if the file is still changing after every retry.
fn retry_disk_race<T>(mut attempt: impl FnMut() -> Result<T>) -> Result<T> {
    for _ in 0..DISK_RACE_RETRIES {
        match attempt() {
            Err(e) if crate::ops::is_working_copy_changed(&e) => {
                std::thread::sleep(DISK_RACE_PAUSE)
            }
            result => return result,
        }
    }
    attempt()
}

/// HEAD's canonical content.
fn head_content(store: &Store, head_rev: &Revision) -> Result<String> {
    String::from_utf8(store.read_object(&head_rev.content_hash)?)
        .context("HEAD content is not valid UTF-8")
}

/// Outcome of a full-content save, decided under the write lock.
enum PostDocOutcome {
    Committed(CommitDocResponse),
    /// The file kept changing on disk while the save ran; neither it nor
    /// HEAD was touched.
    DiskMoved,
    /// A retry of a save already in HEAD's history: nothing is written.
    /// Reports HEAD and the revision that holds the save (`client_rev`).
    AlreadySaved(CommitDocResponse),
    NoChanges,
    UnknownBase,
    /// The working copy changed on disk since the client loaded it, and the
    /// change can't be merged with the save. Carries the working copy.
    DiskConflict {
        head: String,
        content: String,
        reason: DiskConflictReason,
    },
}

/// Why a save was refused over a change on disk; the UI words it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum DiskConflictReason {
    /// The disk edit and the save change the same place.
    Overlap,
    /// The disk edit or the save changes too many lines to merge them (spec
    /// §8.2.1), wherever the changes are.
    WholeDocument,
    /// HEAD moved since the client loaded, and the working copy also holds
    /// uncommitted text. Refused whether or not it overlaps: there is no
    /// common base to merge the three of them from.
    Uncommitted,
    /// The file kept changing while the save ran.
    Changing,
}

/// What a save does about changes made to the working copy outside the
/// editor since the client loaded `base` (both canonical).
#[derive(Debug, PartialEq, Eq)]
enum DiskChanges {
    /// The working copy is still `base`.
    None,
    /// The disk changes and the client's don't overlap; save this instead.
    Merged(String),
    Conflict(DiskConflictReason),
}

/// Three-way merge the client's `canonical` text with the working copy, both
/// descended from `base`. Hunks the merge would settle last-writer-wins are a
/// conflict: unlike two revisions, the working copy side has no revision to
/// recover discarded text from. So are whitespace resolutions, which drop one
/// side's whitespace. With `merge.auto_resolve` on, the strategies that keep
/// both sides' text (keep-both, sub-line, superset) merge as they would in
/// `verso merge`.
fn merge_disk_changes(
    base: &str,
    working: &str,
    canonical: &str,
    auto_resolve: bool,
) -> DiskChanges {
    if working == base {
        return DiskChanges::None;
    }
    let (merged, stats) = verso_core::merge::three_way_merge_with_auto_resolve(
        base,
        working,
        canonical,
        "working-copy",
        "client",
        "",
        "",
        auto_resolve,
    );
    // Whitespace resolution keeps the side with the content change and drops
    // the other side's whitespace change, which in Markdown can be meaning
    // (an indented code block, a hard break).
    if stats.whole_document {
        DiskChanges::Conflict(DiskConflictReason::WholeDocument)
    } else if stats.lww > 0 || stats.whitespace > 0 {
        DiskChanges::Conflict(DiskConflictReason::Overlap)
    } else {
        DiskChanges::Merged(canon::canonicalize(&merged))
    }
}

/// Run synchronous lock-taking store work without stalling a multi-thread
/// Tokio worker. Uses `block_in_place` on multi-thread runtimes and runs
/// inline on current-thread (test) runtimes.
pub(crate) fn run_blocking_store<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

/// Run work that uses the database on a thread where it can block.
pub(crate) async fn spawn_blocking<F, R>(f: F) -> R
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(result) => result,
        Err(e) => match e.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            // Only while the runtime shuts down, which drops this task too.
            Err(e) => panic!("database work was cancelled: {e}"),
        },
    }
}

/// `POST /api/doc`: commit the full document content.
///
/// With `base_rev` equal to HEAD (or absent, the deprecated form) the content
/// is committed on HEAD. When HEAD has moved past `base_rev`, the save is
/// recorded as client revision R plus an auto-merge M, so changes committed
/// since the client loaded are kept; `merge` in the response reports any
/// last-writer-wins overlap.
async fn post_doc(
    Doc(doc): Doc,
    headers: HeaderMap,
    Json(req): Json<CommitDocRequest>,
) -> Response {
    let identity = match request_identity(&headers, &req.identity) {
        Ok(identity) => identity,
        Err(e) => return e.into_response(),
    };
    let store = &doc.store;
    static WARNED_NO_BASE_REV: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    if req.base_rev.is_none()
        && !WARNED_NO_BASE_REV.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        eprintln!(
            "warning: POST /api/doc without base_rev is deprecated; the save overwrites HEAD (logged once)"
        );
    }

    let _guard = doc.write_lock.lock().await;

    let attempt = || -> Result<PostDocOutcome, anyhow::Error> {
        let _store_guard = store.lock()?;
        let mut canonical = canon::canonicalize(&req.content);
        let mut content_hash = canon::content_hash(&canonical);

        let head = store
            .read_head()?
            .context("no HEAD revision (run `verso new`)")?;
        let head_rev = store.read_revision(&head)?;

        let author = resolve_author(store, &identity)?;
        let message = commit_message(req.message.as_deref());
        // The text as sent, before any disk changes are merged into it.
        let (sent, sent_hash) = (canonical.clone(), content_hash.clone());

        // A retry whose first attempt was applied (its response was lost)
        // must not be merged again: with auto-resolve, keep-both would add
        // the same insertion twice. Report the revision that holds it.
        let already_saved = |hash: &str| -> Result<Option<PostDocOutcome>> {
            let Some(base_rev) = req.base_rev.as_deref().filter(|b| *b != head) else {
                return Ok(None);
            };
            let id = &author.contributor.id;
            let Some(saved) = find_saved_revision(store, &head, base_rev, hash, id, message) else {
                return Ok(None);
            };
            Ok(Some(PostDocOutcome::AlreadySaved(CommitDocResponse {
                rev_id: head.clone(),
                content_hash: head_rev.content_hash.clone(),
                content: head_content(store, &head_rev)?,
                merge: None,
                disk_merged: false,
                client_rev: Some(saved),
            })))
        };
        if let Some(outcome) = already_saved(&sent_hash)? {
            return Ok(outcome);
        }

        // The file may have been edited outside the editor since the client
        // loaded it; committing over it would silently drop that edit.
        let base_is_head = req.base_rev.as_deref().is_none_or(|b| b == head);
        let mut disk_merged = false;
        let mut working_copy = None;
        // The file as this attempt read it (None: missing). A deleted file
        // has no edit to keep: the save recreates it, as a save without
        // `base_content` always has. Recorded as empty, so the no-commit
        // paths below still write it back.
        store.check_working_copy_link()?;
        let disk_seen = store.read_working_copy_if_exists()?;
        let seen = disk_seen.as_deref();
        if seen.is_none() && req.base_content.is_some() {
            working_copy = Some(String::new());
        }
        if let (Some(base_content), Some(working_raw)) = (req.base_content.as_deref(), seen) {
            let working = canon::canonicalize(working_raw);
            working_copy = Some(working.clone());
            let base = canon::canonicalize(base_content);
            let auto_resolve = store.read_config()?.merge.auto_resolve;
            let overwrite = req
                .overwrite_disk
                .as_deref()
                .is_some_and(|d| canon::canonicalize(d) == working);
            let conflict = |reason| PostDocOutcome::DiskConflict {
                head: head.clone(),
                content: working_raw.to_string(),
                reason,
            };
            if base_is_head {
                // Overwrite replaces the file, as the user chose.
                if !overwrite {
                    match merge_disk_changes(&base, &working, &canonical, auto_resolve) {
                        DiskChanges::None => {}
                        DiskChanges::Conflict(reason) => return Ok(conflict(reason)),
                        DiskChanges::Merged(merged) => {
                            content_hash = canon::content_hash(&merged);
                            canonical = merged;
                            disk_merged = true;
                        }
                    }
                }
            } else {
                // HEAD moved. The revision merge below takes the client's text
                // as descending from `base_rev`, but the edit started from
                // `base`, which can hold less: after a save that merged disk
                // changes, `base_rev` is that merge while the editor still
                // holds the text it sent. Rebase the edit onto `base_rev`'s
                // content first, or the merge would read the missing disk
                // text as deleted. Overwrite skips it: the user chose their
                // text over what the disk side added, and the revision merge
                // below still keeps the commits made since.
                let base_rev = req.base_rev.as_deref().unwrap_or_default();
                let rev_content = verso_core::store::is_valid_object_name(base_rev)
                    .then(|| store.read_revision(base_rev).ok())
                    .flatten()
                    .and_then(|rev| store.read_object(&rev.content_hash).ok())
                    .and_then(|bytes| String::from_utf8(bytes).ok());
                // An unknown `base_rev` is reported by the merge below.
                if let Some(rev_content) = rev_content.filter(|_| !overwrite) {
                    match merge_disk_changes(&base, &rev_content, &canonical, auto_resolve) {
                        DiskChanges::None => {}
                        DiskChanges::Conflict(reason) => return Ok(conflict(reason)),
                        DiskChanges::Merged(merged) => {
                            content_hash = canon::content_hash(&merged);
                            canonical = merged;
                            // A retry of a save that was rebased like this:
                            // its revision holds the rebased text.
                            if let Some(outcome) = already_saved(&content_hash)? {
                                return Ok(outcome);
                            }
                        }
                    }
                }
                // A commit since the client loaded leaves the working copy at
                // HEAD, which the revision merge covers. Anything else on disk
                // is uncommitted and the save would replace it, even when it
                // is the client's own base (the file was reverted to it after
                // HEAD moved): only an acknowledged Overwrite may.
                if !overwrite && working != head_content(store, &head_rev)? {
                    return Ok(conflict(DiskConflictReason::Uncommitted));
                }
            }
        }

        if head_rev.content_hash == content_hash {
            // Nothing to commit, but the file on disk may still differ: the
            // user chose to overwrite a disk edit with HEAD's text, or the
            // merge came out at HEAD. The save's text is what they asked for.
            // HEAD doesn't move, so the watcher's `doc` event for this write
            // looks like an external edit to a client that is dirty right now
            // (its "File changed on disk" notice shows). Its next save merges
            // against this text as it would any disk edit, so only the notice
            // is off, and only in that window.
            if working_copy.as_ref().is_some_and(|w| *w != canonical) {
                crate::ops::replace_working_copy(store, seen, &canonical)?;
            }
            return Ok(PostDocOutcome::NoChanges);
        }

        if let Some(base_rev) = req.base_rev.as_deref().filter(|b| *b != head) {
            let out = commit_merge_save(
                store,
                &head_rev,
                base_rev,
                &canonical,
                &content_hash,
                &author,
                message,
                seen,
            )?;
            // Nothing to commit (the text is `base_rev`'s, or a retry), but
            // the save passed the disk check, so the user's text is meant to
            // replace what is on disk: leave the file at HEAD, which holds the
            // commits made since as well.
            if matches!(out, PostDocOutcome::NoChanges) {
                if let Some(working) = &working_copy {
                    let head_content = head_content(store, &head_rev)?;
                    if *working != head_content {
                        crate::ops::replace_working_copy(store, seen, &head_content)?;
                    }
                }
            }
            return Ok(out);
        }

        register_author(store, &author)?;
        if disk_merged && sent_hash != content_hash {
            // Two revisions: R, exactly what the client sent (so a retry
            // finds it, and the client's next save can name it as its base),
            // then the disk changes merged on top.
            let client = store_revision_on(
                store,
                &head_rev,
                &sent,
                &sent_hash,
                author.contributor.id.clone(),
                message,
            )?;
            let merged = store_revision_on(
                store,
                &client,
                &canonical,
                &content_hash,
                author.contributor.id,
                DISK_MERGE_MESSAGE,
            )?;
            make_head(store, &merged.rev_id, &canonical, seen)?;
            return Ok(PostDocOutcome::Committed(CommitDocResponse {
                rev_id: merged.rev_id,
                content_hash,
                content: canonical,
                merge: None,
                disk_merged,
                client_rev: Some(client.rev_id),
            }));
        }
        let rev_id = commit_on_head(
            store,
            &head_rev,
            &canonical,
            &content_hash,
            author.contributor.id,
            message,
            seen,
        )?;

        Ok(PostDocOutcome::Committed(CommitDocResponse {
            rev_id,
            content_hash,
            content: canonical,
            merge: None,
            disk_merged,
            client_rev: None,
        }))
    };
    // The file can be written by another program while this save reads,
    // merges and commits. Each attempt compares the file with what it read
    // just before replacing it, and HEAD moves only after that, so a save that
    // lost the race starts over and takes in the newer text. Any revision it
    // stored is unreachable and harmless.
    let result = run_blocking_store(|| {
        let result = if req.base_content.is_some() {
            retry_disk_race(attempt)
        } else {
            // Without `base_content` a save replaces whatever it finds, so
            // starting over would drop the edit: report it instead.
            attempt()
        };
        match result {
            Err(e) if crate::ops::is_working_copy_changed(&e) => Ok(PostDocOutcome::DiskMoved),
            result => result,
        }
    });

    // Publish before releasing the write lock so `doc` events go out in
    // commit order; clients apply them without checking ancestry.
    if let Ok(PostDocOutcome::Committed(resp)) = &result {
        let doc_msg = serde_json::json!({
            "type": "doc",
            "content": resp.content,
            "head": resp.rev_id,
        });
        doc.broadcast(doc_msg);
    }
    drop(_guard);

    match result {
        Ok(PostDocOutcome::Committed(resp) | PostDocOutcome::AlreadySaved(resp)) => {
            (StatusCode::OK, Json(resp)).into_response()
        }
        Ok(PostDocOutcome::NoChanges) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "no changes"})),
        )
            .into_response(),
        Ok(PostDocOutcome::UnknownBase) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "unknown base_rev"})),
        )
            .into_response(),
        // Still moving after every retry (or never retried, see above): let
        // the user choose, as for any conflict, against what is there now.
        Ok(PostDocOutcome::DiskMoved) => {
            let (head, content) = run_blocking_store(|| {
                let _guard = store.read_lock().ok();
                (
                    store.read_head().ok().flatten(),
                    store.read_working_copy().unwrap_or_default(),
                )
            });
            (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": "the file changed on disk during this save",
                    "code": "WORKING_COPY_CONFLICT",
                    "reason": DiskConflictReason::Changing,
                    "head": head,
                    "content": content,
                })),
            )
                .into_response()
        }
        Ok(PostDocOutcome::DiskConflict {
            head,
            content,
            reason,
        }) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "the file changed on disk and conflicts with this save",
                "code": "WORKING_COPY_CONFLICT",
                "reason": reason,
                "head": head,
                "content": content,
            })),
        )
            .into_response(),
        // Messages shown to the user don't name the server's files.
        Err(e) => AppError(e).into_response_for(store),
    }
}

/// Outcome of a targeted-edits request, decided under the write lock.
enum DocEditsOutcome {
    Committed(DocEditsResponse),
    NoChanges,
    Conflict {
        head: String,
        content: String,
        rejected: Vec<verso_core::edit::Rejection>,
    },
}

/// `POST /api/doc/edits`: apply anchored edits and commit them on HEAD.
///
/// Edits are resolved by `verso_core::edit::apply_edits` against the working
/// copy, not the HEAD object: `GET /api/doc` serves the working copy, so
/// that's what clients anchor against, and committing HEAD+edits would also
/// overwrite uncommitted local changes in the file. As with `post_doc`, any
/// such local changes are committed along with the edits. A client with a
/// stale `base_rev` doesn't revert anything written since it loaded. Edits
/// that don't resolve are reported in `rejected`; if none resolve the
/// response is 409 with the current working-copy content.
async fn post_doc_edits(
    Doc(doc): Doc,
    headers: HeaderMap,
    req: Result<Json<DocEditsRequest>, JsonRejection>,
) -> Response {
    let req = match req {
        Ok(Json(req)) => req,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": e.body_text()})),
            )
                .into_response()
        }
    };
    let identity = match request_identity(&headers, &req.identity) {
        Ok(identity) => identity,
        Err(e) => return e.into_response(),
    };
    if req.edits.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "no edits"})),
        )
            .into_response();
    }
    if req.edits.len() > verso_core::edit::MAX_EDITS {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": format!("too many edits (max {})", verso_core::edit::MAX_EDITS)
            })),
        )
            .into_response();
    }

    let _guard = doc.write_lock.lock().await;
    let store = &doc.store;

    // HEAD and the file as the first attempt read them: the closest to what
    // the client saw, so a retry still judges the anchors against that.
    let mut first_read: Option<(String, String)> = None;
    let attempt = || -> Result<DocEditsOutcome> {
        let _store_guard = store.lock()?;
        let head = store
            .read_head()?
            .context("no HEAD revision (run `verso new`)")?;
        let head_rev = store.read_revision(&head)?;
        let working = store.read_working_copy()?;
        let (first_head, first_working) =
            first_read.get_or_insert_with(|| (head.clone(), working.clone()));

        // What the client anchored against: the working copy if it loaded
        // the current HEAD, else the base revision's content. `base_rev` is
        // client input and becomes a file name, so only well-formed revision
        // IDs are looked up.
        let base_content = if req.base_rev == *first_head {
            Some(first_working.clone())
        } else if verso_core::store::is_valid_object_name(&req.base_rev) {
            store
                .read_revision(&req.base_rev)
                .and_then(|rev| store.read_object(&rev.content_hash))
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
        } else {
            None
        };

        // Once the file has changed under a first attempt the offsets may
        // point at an identical neighbour of the line the client meant, so
        // only edits to unique lines are retried.
        let (new_content, outcomes) = if working == *first_working {
            verso_core::edit::apply_edits(
                &working,
                &head,
                &req.base_rev,
                base_content.as_deref(),
                &req.edits,
            )
        } else {
            verso_core::edit::apply_edits_to_changed_text(
                &working,
                base_content.as_deref(),
                &req.edits,
            )
        };
        let rejected = verso_core::edit::rejections(&outcomes);
        if rejected.len() == outcomes.len() {
            return Ok(DocEditsOutcome::Conflict {
                head,
                content: working,
                rejected,
            });
        }

        let canonical = canon::canonicalize(&new_content);
        let content_hash = canon::content_hash(&canonical);
        // Edits that leave the working copy as it was (after canonicalization,
        // so whitespace-only edits count) are a no-op even if the working copy
        // itself differs from HEAD; otherwise its local changes would be
        // committed with no effective edit.
        if content_hash == canon::content_hash(&canon::canonicalize(&working)) {
            return Ok(DocEditsOutcome::NoChanges);
        }
        // The edits undo the working copy's local changes (a box unticked in
        // the file, ticked again in the browser): there is nothing to commit,
        // but the file must say what the reader asked for.
        if head_rev.content_hash == content_hash {
            // Records made on the working copy carry HEAD's ID too, which
            // `make_head` takes to mean they are anchored in HEAD's text.
            let on_working_copy: Vec<serde_json::Value> = store
                .read_comments()?
                .into_iter()
                .filter(|c| c.pointer("/anchor/rev").and_then(|v| v.as_str()) == Some(&head))
                .collect();
            make_head(store, &head, &canonical, Some(&working))?;
            let changed: Vec<Range<usize>> = req
                .edits
                .iter()
                .zip(&outcomes)
                .filter_map(|(edit, outcome)| match *outcome {
                    verso_core::edit::EditOutcome::Applied { start, end } => {
                        Some(changed_ranges(&working, start..end, &edit.replacement))
                    }
                    _ => None,
                })
                .flatten()
                .collect();
            let working = (working.as_str(), changed.as_slice());
            reanchor_from_working_copy(store, on_working_copy, working, &canonical, &head)?;
            return Ok(DocEditsOutcome::Committed(DocEditsResponse {
                rev_id: head,
                content_hash,
                content: canonical,
                rejected,
            }));
        }

        let contributor_id = resolve_and_register_author(store, &identity)?;
        let message = commit_message(req.message.as_deref());
        let rev_id = commit_on_head(
            store,
            &head_rev,
            &canonical,
            &content_hash,
            contributor_id,
            message,
            Some(&working),
        )?;

        Ok(DocEditsOutcome::Committed(DocEditsResponse {
            rev_id,
            content_hash,
            content: canonical,
            rejected,
        }))
    };
    let result = run_blocking_store(|| retry_disk_race(attempt));

    // Publish before releasing the write lock so `doc` events go out in
    // commit order; clients apply them without checking ancestry.
    if let Ok(DocEditsOutcome::Committed(resp)) = &result {
        let doc_msg = serde_json::json!({
            "type": "doc",
            "content": resp.content,
            "head": resp.rev_id,
        });
        doc.broadcast(doc_msg);
    }
    drop(_guard);

    match result {
        Ok(DocEditsOutcome::Committed(resp)) => (StatusCode::OK, Json(resp)).into_response(),
        Ok(DocEditsOutcome::NoChanges) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "no changes"})),
        )
            .into_response(),
        Ok(DocEditsOutcome::Conflict {
            head,
            content,
            rejected,
        }) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "no edits could be applied",
                "head": head,
                "content": content,
                "rejected": rejected,
            })),
        )
            .into_response(),
        Err(e) => AppError(e).into_response(),
    }
}

async fn get_revisions(Doc(doc): Doc) -> Result<Json<Vec<RevisionResponse>>, AppError> {
    Ok(Json(build_revisions_response(&doc.store)?))
}

async fn get_revision(
    Doc(doc): Doc,
    AxumPath(ItemPath { id }): AxumPath<ItemPath>,
) -> Result<Json<RevisionApiResponse>, AppError> {
    Ok(Json(RevisionApiResponse {
        detail: build_revision_detail_response(&doc.store, &id)?,
        assets_by_rev: true,
    }))
}

fn build_revision_detail_response(store: &Store, id: &str) -> Result<RevisionDetailResponse> {
    run_blocking_store(|| {
        let _guard = store.read_lock()?;
        let rev = resolve_revision(store, id)?;
        let content = document_api::revision_content(store, &rev)?;
        Ok(RevisionDetailResponse {
            revision: rev.into(),
            content,
        })
    })
}

async fn get_contributors(Doc(doc): Doc) -> Result<Json<Vec<Contributor>>, AppError> {
    let contributors = run_blocking_store(|| doc.store.read_contributors())?;
    Ok(Json(contributors))
}

/// The comments and suggestions of `doc`, and its `HEAD` if that can be read.
fn read_annotations(doc: &DocRuntime) -> Result<(Vec<serde_json::Value>, Option<String>)> {
    run_blocking_store(|| {
        let _guard = doc.store.read_lock()?;
        let annotations = doc.store.read_comments()?;
        Ok((annotations, doc.store.read_head().ok().flatten()))
    })
}

async fn get_comments(Doc(doc): Doc) -> impl IntoResponse {
    match read_annotations(&doc) {
        Err(e) => AppError(e).into_response(),
        Ok((comments, head)) => {
            let mut resp = Json(comments).into_response();
            if let Some(rev_id) = head {
                if let Ok(hv) = format!("\"{}\"", rev_id).parse() {
                    resp.headers_mut().insert(header::ETAG, hv);
                }
            }
            resp
        }
    }
}

#[derive(Serialize)]
struct PushResponse {
    url: String,
}

async fn post_push(Doc(doc): Doc) -> Result<Response, AppError> {
    push_store(&doc.store).await
}

/// Whether a document can be pushed by the Share button. The UI asks before
/// pushing, so a document without a remote never sends a push that fails.
#[derive(Serialize)]
struct ShareInfo {
    /// The document has at least one remote configured.
    shared: bool,
    /// The `verso share <file>` command that publishes it, when it has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
}

/// Whether `store` has any remote. Share pushes only when it does.
fn has_remote(store: &Store) -> Result<bool> {
    run_blocking_store(|| Ok(!store.read_config()?.remotes.is_empty()))
}

async fn get_share(Doc(doc): Doc) -> Result<Json<ShareInfo>, AppError> {
    let verso_api::ShareInfo { shared, command } = document_api::share_info(&doc.store)?;
    Ok(Json(ShareInfo { shared, command }))
}

/// Push `store` to its `origin` remote (the Share button).
async fn push_store(store: &Store) -> Result<Response, AppError> {
    // No remote at all is not a failure: the document simply hasn't been
    // shared. Return a distinct code so the UI can explain how to share it
    // instead of showing an error. Other remote problems (no `origin`, network)
    // stay real errors; an empty doc_id is a 409 (see `MissingDocIdError`).
    if !has_remote(store)? {
        let command = share_command(store);
        return Ok((
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": format!("this document has no remote — run `{command}` to publish it"),
                "code": "no_remote",
                "command": command,
            })),
        )
            .into_response());
    }

    let result = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        crate::cli::push_to_remote(store, "origin"),
    )
    .await
    .map_err(|_| anyhow::anyhow!("push timed out after 30 seconds"))??;
    Ok(Json(PushResponse { url: result.url }).into_response())
}

/// The `verso share <file>` command for this document, ready to paste into
/// the terminal `verso serve` was started from: the path is relative to the
/// server's working directory when the document lives under it (absolute
/// otherwise) and shell-quoted.
fn share_command(store: &Store) -> String {
    format!(
        "verso share {}",
        crate::cli::shell_quote(&crate::cli::display_doc_path(store))
    )
}

/// Return the stored comment/suggestion with `id`, if any. Lets a retried
/// POST (same client `created_at`, so same id) return the original record
/// instead of appending a duplicate.
fn find_existing_item(store: &Store, id: &str) -> anyhow::Result<Option<serde_json::Value>> {
    Ok(store
        .read_comments()?
        .into_iter()
        .find(|v| v.get("id").and_then(|i| i.as_str()) == Some(id)))
}

/// `Some(409 response)` when `from_rev` is set and no longer HEAD.
fn check_from_rev(
    store: &Store,
    from_rev: Option<&str>,
) -> anyhow::Result<Option<(StatusCode, Json<serde_json::Value>)>> {
    let Some(from_rev) = from_rev else {
        return Ok(None);
    };
    let head = store.read_head()?;
    if head.as_deref() == Some(from_rev) {
        return Ok(None);
    }
    Ok(Some((
        StatusCode::CONFLICT,
        Json(serde_json::json!({
            "error": "stale_revision",
            "head": head,
        })),
    )))
}

async fn post_comment(
    Doc(doc): Doc,
    headers: HeaderMap,
    Json(req): Json<CreateCommentRequest>,
) -> Response {
    let identity = match request_identity(&headers, &req.identity) {
        Ok(identity) => identity,
        Err(e) => return e.into_response(),
    };
    let store = &doc.store;
    let _guard = doc.write_lock.lock().await;

    // The anchor is stored as sent, unknown keys included, one level down.
    let stored = serde_json::json!({"anchor": req.anchor});
    if let Err(e) = verso_core::record_json::check_record_json("comment", &stored) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": e.to_string()})),
        )
            .into_response();
    }

    let typed_anchor: Option<Anchor> = match req.anchor.as_ref() {
        Some(anchor_val) => match serde_json::from_value::<Anchor>(anchor_val.clone()) {
            Ok(anchor) => {
                if anchor.end <= anchor.start {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "error": "anchor.end must be greater than anchor.start",
                        })),
                    )
                        .into_response();
                }
                Some(anchor)
            }
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": "invalid anchor",
                    })),
                )
                    .into_response();
            }
        },
        None => None,
    };

    let result: Result<(StatusCode, Json<serde_json::Value>), AppError> =
        run_blocking_store(|| {
            let _store_guard = store.lock()?;
            let author = resolve_author(store, &identity)?;
            let Contributor {
                id: contributor_id,
                name,
                email,
                ..
            } = author.contributor.clone();

            let now =
                crate::time::resolve_created_at(req.created_at.as_deref(), chrono::Utc::now());

            let id = objects::compute_comment_id(
                &contributor_id,
                &now,
                &req.body,
                req.parent_comment_id.as_deref(),
                typed_anchor.as_ref(),
            );

            // Replay of a request that already landed. Checked before `from_rev`
            // so a retry still succeeds after HEAD has moved.
            if let Some(existing) = find_existing_item(store, &id)? {
                return Ok((StatusCode::OK, Json(existing)));
            }
            if let Some(conflict) = check_from_rev(store, req.from_rev.as_deref())? {
                return Ok(conflict);
            }

            // Register contributor if not already present
            register_author(store, &author)?;

            let thread_id = req.thread_id.unwrap_or_else(|| id.clone());

            let comment = serde_json::json!({
                "id": id,
                "type": "comment",
                "thread_id": thread_id,
                "parent_comment_id": req.parent_comment_id,
                "contributor": contributor_id,
                "contributor_name": name,
                "contributor_email": email,
                "body": req.body,
                "created_at": now,
                "last_modified": now,
                "anchor": req.anchor,
                "status": "active",
                "resolved_at": null,
                "resolved_by": null,
                "deleted_at": null,
            });

            let line = serde_json::to_string(&comment)?;
            store.append_comment(&line)?;

            Ok((StatusCode::CREATED, Json(comment)))
        });

    // Release write_lock before the websocket broadcast — the lock's purpose is to
    // serialize the check+append, not to hold across I/O that doesn't touch comments.jsonl.
    drop(_guard);

    match result {
        Ok((status, body)) => {
            // Only a fresh insert is news to subscribers.
            if status == StatusCode::CREATED {
                let ws_msg = serde_json::json!({"type": "comment", "comment": body.0.clone()});
                doc.broadcast(ws_msg);
            }
            (status, body).into_response()
        }
        Err(e) => e.into_response(),
    }
}

// ---------------------------------------------------------------------------
// REST handlers — suggestions
// ---------------------------------------------------------------------------

async fn get_suggestions(Doc(doc): Doc) -> Result<Json<Vec<serde_json::Value>>, AppError> {
    let (all, _) = read_annotations(&doc)?;
    let suggestions: Vec<_> = all
        .into_iter()
        .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("suggestion"))
        .collect();
    Ok(Json(suggestions))
}

/// Whether `rev` is a well-formed revision ID (64 lowercase hex characters). An
/// anchor's `rev` is client input and names an object file, so only look it up
/// if this is true.
pub(crate) fn is_well_formed_rev(rev: &str) -> bool {
    rev.len() == 64 && rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Spec §16.2: a suggestion's `exact` must be the source text it replaces.
/// One holding rendered text (markup stripped) could never be accepted, and
/// re-anchoring would flag it STALE on the next commit, so reject it up front
/// with 422. Only checked when `anchor.rev` names a revision this store holds;
/// for HEAD, a match against the (possibly uncommitted) working copy also counts.
fn check_suggestion_exact(
    store: &Store,
    anchor: &Anchor,
) -> Result<Option<(StatusCode, Json<serde_json::Value>)>, AppError> {
    if !is_well_formed_rev(&anchor.rev) {
        return Ok(None);
    }
    let Ok(rev) = store.read_revision(&anchor.rev) else {
        return Ok(None);
    };
    let content = String::from_utf8(store.read_object(&rev.content_hash)?)?;
    if verso_core::reanchor::anchor_holds_exact(&content, anchor) {
        return Ok(None);
    }
    // `/api/doc` serves the working copy paired with HEAD (`build_doc_response`),
    // so a UI anchor on an uncommitted working copy carries working-copy offsets
    // under HEAD's ID. Accept a match there too: accepting the suggestion splices
    // the working copy, not the committed revision.
    if store.read_head()?.as_deref() == Some(anchor.rev.as_str())
        && verso_core::reanchor::anchor_holds_exact(&store.read_working_copy()?, anchor)
    {
        return Ok(None);
    }
    Ok(Some((
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(serde_json::json!({
            "error": "anchor.exact does not match the source text at anchor.start..anchor.end of anchor.rev",
        })),
    )))
}

/// Whether byte `at` of `text` is inside a word or number: `Go` is not in `Google`, nor
/// `10` in `10.5`. Only for ASCII, as in some scripts any character can begin a word.
fn is_in_word(text: &str, at: usize) -> bool {
    let bytes = text.as_bytes();
    let is_digit = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_digit);
    let is_word = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_alphanumeric);
    let is_point = |at: usize| {
        at > 0 && matches!(bytes.get(at), Some(b'.' | b',')) && is_digit(at - 1) && is_digit(at + 1)
    };
    at > 0 && ((is_word(at - 1) && is_word(at)) || is_point(at) || is_point(at - 1))
}

/// How often the anchor's text occurs in the canonical `text` with its context, ignoring
/// differences in whitespace. `full` is the anchor with all the context it could have.
fn count_copies(text: &str, anchor: &Anchor, full: &Anchor) -> usize {
    use unicode_normalization::UnicodeNormalization;
    use verso_core::reanchor::normalize_ws;

    let with_context = format!("{}{}{}", anchor.prefix, anchor.exact, anchor.suffix);
    let with_context = normalize_ws(&with_context.nfc().collect::<String>());
    if with_context.trim().is_empty() {
        return 0;
    }
    let text = normalize_ws(text);
    // Where it can have no context, the text ended with its block, and re-anchoring
    // wouldn't take part of a word for it.
    verso_core::edit::occurrences(&text, &with_context)
        .filter(|&(start, _)| {
            let end = start + with_context.len();
            !(full.prefix.is_empty() && is_in_word(&text, start)
                || full.suffix.is_empty() && is_in_word(&text, end))
        })
        .count()
}

/// Whether the anchor was made on the committed text `content`, going by its offsets and
/// what is around them. As in `AnchoredText::locate`, one with context on one side only
/// ended its block on the other, and one without any may be from a client that sends none.
fn fits_committed(content: &str, anchor: &Anchor) -> bool {
    use verso_core::reanchor::anchor_fits;
    if !anchor_fits(content, anchor) {
        return false;
    }
    if anchor.prefix.is_empty() && anchor.suffix.is_empty() {
        let at = verso_core::edit::usv_range_to_bytes(content, anchor.start, anchor.end);
        return at
            .is_some_and(|(start, end)| !is_in_word(content, start) && !is_in_word(content, end));
    }
    ends_blocks_like(content, anchor)
}

/// Whether, at the anchor's offsets, a block of `content` begins if the anchor has no
/// prefix, and ends if it has no suffix.
fn ends_blocks_like(content: &str, anchor: &Anchor) -> bool {
    let there = verso_core::anchor::build_anchor(content, &anchor.rev, anchor.start, anchor.end);
    (!anchor.prefix.is_empty() || there.prefix.trim().is_empty())
        && (!anchor.suffix.is_empty() || there.suffix.trim().is_empty())
}

/// `anchor`, made on `file`, as an anchor on `text`, the canonical form of `file`: with
/// all the context there, and with only the context that `anchor` has. `None` if it wasn't
/// made on `file`, or nothing is left of its text.
///
/// Offsets in the file also count a byte order mark and the `\r` of CRLF. The context can
/// start with half of a decomposed character, or a character off after a byte order mark.
fn canonical_anchors(file: &str, text: &str, anchor: &Anchor) -> Option<(Anchor, Anchor)> {
    if !verso_core::reanchor::anchor_fits(file, anchor) {
        return None;
    }
    let (start, end) = verso_core::edit::usv_range_to_bytes(file, anchor.start, anchor.end)?;
    let position = |at| {
        let at = crate::ops::canonical_offset(file, text, at);
        text[..at].chars().count()
    };
    let full = verso_core::anchor::build_anchor(text, &anchor.rev, position(start), position(end));
    if full.exact.is_empty() {
        return None;
    }
    // The text next to the anchored text isn't at the start or end of a document.
    let before = canon::canonicalize(&format!("{}x", anchor.prefix));
    let before = before.strip_suffix("x\n").unwrap_or("");
    let after = canon::canonicalize(&format!("x{}", anchor.suffix));
    let after = after.strip_prefix('x').unwrap_or("").trim_end_matches('\n');
    let same = |a: &mut dyn Iterator<Item = char>, b: &mut dyn Iterator<Item = char>| {
        a.zip(b).take_while(|(a, b)| a == b).count()
    };
    let kept_before = same(&mut full.prefix.chars().rev(), &mut before.chars().rev());
    let kept_after = same(&mut full.suffix.chars(), &mut after.chars());
    let left_out = full.prefix.chars().count() - kept_before;
    let own = Anchor {
        prefix: full.prefix.chars().skip(left_out).collect(),
        suffix: full.suffix.chars().take(kept_after).collect(),
        ..full.clone()
    };
    Some((full, own))
}

/// Refuse, with 409, a suggestion on text that may be an uncommitted copy of other
/// text. An anchor doesn't say which of the two it was made on, so if the copy were
/// removed again, accepting the suggestion could replace the original.
fn check_uncommitted_copy(
    store: &Store,
    anchor: &Anchor,
) -> Result<Option<(StatusCode, Json<serde_json::Value>)>, AppError> {
    let Some(file) = store.read_working_copy_if_exists()? else {
        return Ok(None);
    };
    let head_rev = store.read_head()?;
    let head = match &head_rev {
        Some(head) => match crate::ops::revision_text(store, head) {
            Some(text) => text,
            // Nothing to compare with, as in `check_suggestion_exact`.
            None => return Ok(None),
        },
        None => String::new(),
    };
    let text = canon::canonicalize(&file);
    if text == head {
        return Ok(None);
    }
    // It was made on an older revision, by a client that doesn't send `from_rev`.
    if Some(&anchor.rev) != head_rev.as_ref()
        && crate::ops::revision_text(store, &anchor.rev)
            .is_some_and(|text| fits_committed(&text, anchor))
    {
        return Ok(None);
    }
    // Offsets that fit the file are for that, even if they happen to fit HEAD as well.
    let canonical = canonical_anchors(&file, &text, anchor);
    let is_committed = match &canonical {
        Some((full, own)) => {
            verso_core::reanchor::anchor_fits(&head, own) && ends_blocks_like(&head, full)
        }
        None => fits_committed(&head, anchor),
    };
    if is_committed {
        return Ok(None);
    }
    let (full, own) = canonical
        .as_ref()
        .map_or((anchor, anchor), |(full, own)| (full, own));
    let copies = count_copies(&text, own, full);
    if copies < 2 || copies <= count_copies(&head, own, full) {
        return Ok(None);
    }
    Ok(Some((
        StatusCode::CONFLICT,
        Json(serde_json::json!({
            "error": "This text has an uncommitted copy. Commit first, then suggest again.",
            "code": "UNCOMMITTED_COPY",
        })),
    )))
}

async fn post_suggestion(
    Doc(doc): Doc,
    headers: HeaderMap,
    Json(req): Json<CreateSuggestionRequest>,
) -> Response {
    let identity = match request_identity(&headers, &req.identity) {
        Ok(identity) => identity,
        Err(e) => return e.into_response(),
    };
    let store = &doc.store;
    let _guard = doc.write_lock.lock().await;

    // The anchor is stored as sent, unknown keys included, one level down.
    let stored = serde_json::json!({"anchor": req.anchor});
    if let Err(e) = verso_core::record_json::check_record_json("suggestion", &stored) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": e.to_string()})),
        )
            .into_response();
    }

    let typed_anchor: Anchor = match serde_json::from_value::<Anchor>(req.anchor.clone()) {
        Ok(anchor) => {
            if anchor.end <= anchor.start {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": "anchor.end must be greater than anchor.start",
                    })),
                )
                    .into_response();
            }
            // `check_suggestion_exact` skips an unknown `anchor.rev`, so this is
            // the only check that keeps an empty anchor out (spec §4.2).
            if anchor.exact.is_empty() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": "anchor.exact must not be empty",
                    })),
                )
                    .into_response();
            }
            anchor
        }
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "invalid anchor",
                })),
            )
                .into_response();
        }
    };

    let result: Result<(StatusCode, Json<serde_json::Value>), AppError> =
        run_blocking_store(|| {
            let _store_guard = store.lock()?;
            let author = resolve_author(store, &identity)?;
            let Contributor {
                id: contributor_id,
                name,
                email,
                ..
            } = author.contributor.clone();

            let now =
                crate::time::resolve_created_at(req.created_at.as_deref(), chrono::Utc::now());
            let id = objects::compute_suggestion_id(
                &contributor_id,
                &now,
                &req.replacement,
                &typed_anchor,
            );

            // Replay of a request that already landed — see post_comment.
            if let Some(existing) = find_existing_item(store, &id)? {
                return Ok((StatusCode::OK, Json(existing)));
            }
            if let Some(conflict) = check_from_rev(store, req.from_rev.as_deref())? {
                return Ok(conflict);
            }
            if let Some(rejection) = check_suggestion_exact(store, &typed_anchor)? {
                return Ok(rejection);
            }
            if let Some(refusal) = check_uncommitted_copy(store, &typed_anchor)? {
                return Ok(refusal);
            }

            // Register contributor if not already present (same as post_comment)
            register_author(store, &author)?;

            let suggestion = serde_json::json!({
                "id": id,
                "type": "suggestion",
                "contributor": contributor_id,
                "contributor_name": name,
                "contributor_email": email,
                "created_at": now,
                "last_modified": now,
                "anchor": req.anchor,
                "replacement": req.replacement,
                "status": "pending",
                "applied_at": null,
                "applied_in_rev": null,
                "accepted_by": null,
                "rejected_by": null,
                "rejection_reason": null,
            });

            let line = serde_json::to_string(&suggestion)?;
            store.append_comment(&line)?;

            Ok((StatusCode::CREATED, Json(suggestion)))
        });

    // Release write_lock before the websocket broadcast — the lock's purpose is to
    // serialize the check+append, not to hold across I/O that doesn't touch comments.jsonl.
    drop(_guard);

    match result {
        Ok((status, body)) => {
            if status == StatusCode::CREATED {
                let ws_msg =
                    serde_json::json!({"type": "suggestion", "suggestion": body.0.clone()});
                doc.broadcast(ws_msg);
            }
            (status, body).into_response()
        }
        Err(e) => e.into_response(),
    }
}

/// The suggestion `id` in `all`. A missing one is 404.
fn find_suggestion<'a>(all: &'a [serde_json::Value], id: &str) -> Result<&'a serde_json::Value> {
    all.iter()
        .find(|v| {
            v.get("id").and_then(|i| i.as_str()) == Some(id)
                && v.get("type").and_then(|t| t.as_str()) == Some("suggestion")
        })
        .ok_or_else(|| NotFoundError("suggestion not found".into()).into())
}

/// Fail unless `suggestion` is pending. If it no longer is (already accepted,
/// rejected, ...), that is 409, so a client acting on a stale view gets a
/// reason rather than a server error.
fn check_pending(suggestion: &serde_json::Value) -> Result<()> {
    let msg = match suggestion.get("status").and_then(|s| s.as_str()) {
        Some("pending") => return Ok(()),
        Some("accepted") => "suggestion was already accepted".to_string(),
        Some("rejected") => "suggestion was already rejected".to_string(),
        Some("not_applicable") => {
            "suggestion no longer applies: an overlapping suggestion was accepted".to_string()
        }
        Some(status) => format!("suggestion is not pending (status: {status})"),
        None => "suggestion is not pending".to_string(),
    };
    Err(ConflictError(msg).into())
}

/// Whether the author of `suggestion` is `sender`, who sent a request. A person and
/// their agents have different IDs but the same email (spec §5.1.1). Nobody is the author
/// if the request says nothing about who sent it, or if the suggestion is by a reserved
/// identity such as `anonymous`: the email inside a suggestion is only for display.
///
/// This keeps people from undoing someone else's rejection by mistake. It isn't a security
/// boundary: who sent it is what the request claims, as for every write (spec Appendix B.2),
/// and whoever may write here can edit the document anyway.
fn is_author(store: &Store, suggestion: &serde_json::Value, sender: &Contributor) -> Result<bool> {
    let author = suggestion["contributor"].as_str().unwrap_or("");
    let is_reserved = objects::is_reserved_contributor;
    if is_reserved(&sender.id) || is_reserved(author) || sender.email.trim().is_empty() {
        return Ok(false);
    }
    if sender.id == author {
        return Ok(true);
    }
    let contributors = store.read_contributors()?;
    let record = contributors.iter().find(|c| c.id == author);
    Ok(record.is_some_and(|c| c.email.to_lowercase() == sender.email.to_lowercase()))
}

/// What was read from the store, or `None` if that failed. Says why on stderr, unless it is
/// only missing, as in an incomplete history.
fn ok_or_warn<T>(read: Result<T>) -> Option<T> {
    let is_missing = |e: &anyhow::Error| {
        e.downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    };
    read.inspect_err(|e| {
        if !is_missing(e) {
            // It can quote what a damaged file has.
            let why = format!("{e:#}").replace('\n', " ");
            eprintln!("warning: {}", crate::terminal::printable(&why));
        }
    })
    .ok()
}

/// Where the text of a rejected suggestion is in `HEAD`, and its anchor there. An error if
/// that isn't certain, or if `content`, the working copy, has uncommitted changes, which
/// would be committed with the suggestion.
fn locate_rejected(
    store: &Store,
    anchor: &Anchor,
    head: Option<(&str, &str)>,
    content: &str,
) -> Result<(Anchor, std::ops::Range<usize>)> {
    let head = head.ok_or_else(|| ConflictError("nothing is committed yet".into()))?;
    crate::ops::check_committed(store, content)?;
    let revision = |rev: &str| {
        if !is_well_formed_rev(rev) {
            return None;
        }
        ok_or_warn(store.read_revision(rev))
    };
    let parents = |rev: &str| Some(revision(rev)?.parents);
    let text_of = |rev: &str| {
        let hash = revision(rev)?.content_hash;
        let text = store.read_object(&hash).and_then(|bytes| {
            String::from_utf8(bytes).with_context(|| format!("object {hash} is not text"))
        });
        ok_or_warn(text)
    };
    let found = verso_core::rejected::locate_rejected(anchor, head, content, parents, text_of)
        .map_err(|e| ConflictError(format!("{e}; make a new suggestion instead")))?;
    #[cfg(test)]
    crate::ops::outside_edit::run(store);
    Ok(found)
}

/// The 400 for a malformed optional JSON body.
fn invalid_body(e: serde_json::Error) -> AppError {
    BadRequestError(format!("invalid request body: {e}")).into()
}

async fn accept_suggestion(
    Doc(doc): Doc,
    headers: HeaderMap,
    AxumPath(ItemPath { id }): AxumPath<ItemPath>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    let body = BodyIdentity::from_optional_json(&headers, &body).map_err(invalid_body)?;
    accept_suggestion_as(&doc, &id, &request_identity(&headers, &body)?).await
}

/// Why a suggestion can't be accepted, and what to do about it. `is_dirty` is
/// whether the file differs from `HEAD`.
fn not_located_message(not_located: &crate::ops::NotLocated, is_dirty: bool) -> String {
    use verso_core::reanchor::UnsureAnchor;
    let reason = match not_located.unsure {
        Some(unsure) => format!("cannot tell what to replace: {unsure}"),
        None if not_located.in_head => {
            "the text the suggestion replaces is not in the current revision".to_string()
        }
        None => "the text the suggestion replaces is no longer in the document".to_string(),
    };
    // Committing would attach the suggestion to the text that is there now,
    // which is only right if that is the same text.
    let hint = match not_located.unsure {
        // Nothing done to the file brings back what a commit changed.
        _ if not_located.in_head => "; reject it and make it again",
        Some(UnsureAnchor::Repeated) if !is_dirty => "",
        Some(UnsureAnchor::Repeated) => {
            "; commit the changes to the file first, \
             and check which one the suggestion is on"
        }
        _ if !is_dirty => {
            ", or the suggestion was made on uncommitted text that is gone; \
             reject it and make it again"
        }
        _ => {
            "; undo the changes to it, or reject the suggestion and make it again. \
             If it was made on uncommitted text that is gone, only the latter helps"
        }
    };
    format!("{reason}{hint}")
}

async fn accept_suggestion_as(
    doc: &DocRuntime,
    id: &str,
    identity: &WriteIdentity,
) -> Result<Json<serde_json::Value>, AppError> {
    let store = &doc.store;
    // Hold accept_lock for the entire read-modify-write to prevent TOCTOU races.
    let _accept_guard = doc.accept_lock.lock().await;
    // Hold write_lock to prevent concurrent append_comment calls from interleaving
    // bytes in comments.jsonl (lock ordering: accept_lock first, write_lock second).
    let _write_guard = doc.write_lock.lock().await;

    // Nothing is recorded or broadcast before the file is replaced, so an
    // attempt that finds it changed can start over.
    let (updated, canonical, new_rev_id) = run_blocking_store(|| {
        retry_disk_race(|| -> Result<(serde_json::Value, String, String)> {
            let _store_guard = store.lock()?;
            let all = store.read_comments()?;
            let suggestion = find_suggestion(&all, id)?.clone();
            // The page's Undo: its author can accept a suggestion that was rejected.
            let is_rejected = suggestion["status"] == "rejected";
            let mut sender = None;
            if is_rejected {
                let author = resolve_author(store, identity)?;
                if !is_author(store, &suggestion, &author.contributor)? {
                    let msg = "only its author can accept a suggestion that was rejected";
                    return Err(ForbiddenError(msg.into()).into());
                }
                sender = Some(author);
            } else {
                check_pending(&suggestion)?;
            }

            // Spec §16.2: only apply an ATTACHED suggestion. A STALE one's anchored text
            // has changed, and an ORPHANED one's can't be located, so the replacement
            // would land on a different span than it was written for. A rejected one isn't
            // re-anchored, so unless its anchor is for HEAD, its state is an old one, and
            // `locate_rejected` finds out below.
            let is_old_state = is_rejected
                && suggestion["anchor"]["rev"].as_str() != store.read_head()?.as_deref();
            let state = suggestion.get("anchor_state").and_then(|s| s.as_str());
            let detached = match state.filter(|_| !is_old_state) {
                Some("stale") => {
                    Some("suggestion is stale: the text it replaces, or the text around it, has changed since it was made")
                }
                Some("orphaned") => {
                    Some("suggestion is orphaned: the text it replaces can no longer be located")
                }
                _ => None,
            };
            if let Some(msg) = detached {
                return Err(ConflictError(msg.into()).into());
            }

            let typed_anchor: Anchor = serde_json::from_value(
                suggestion
                    .get("anchor")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing anchor"))?,
            )
            .map_err(|e| anyhow::anyhow!("invalid anchor: {}", e))?;

            // An empty anchor marks no text, so there is nothing to replace. Create
            // refuses these now, but older stores (`suggest create` on a blank line,
            // before it refused them) can hold them: refuse with a reason, not a 500.
            if typed_anchor.exact.is_empty() {
                return Err(ConflictError(
                    "suggestion has an empty anchor: it marks no text to replace".into(),
                )
                .into());
            }

            let replacement = suggestion
                .get("replacement")
                .and_then(|r| r.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing replacement"))?
                .to_string();

            let content = store.read_working_copy()?;

            // The result is canonicalized anyway, and anchors are for canonical text.
            let text = canon::canonicalize(&content);
            let head = match store.read_head()? {
                Some(head) => Some((head, crate::ops::head_text(store)?)),
                None => None,
            };
            let head = head
                .as_ref()
                .map(|(rev, text)| (rev.as_str(), text.as_str()));
            let target = crate::ops::AcceptTarget::new(store, &text, &content, head);
            let is_dirty = head.is_some_and(|(_, head)| head != text);
            let (typed_anchor, found) = if is_rejected {
                locate_rejected(store, &typed_anchor, head, &content)?
            } else {
                let found = target
                    .locate(&typed_anchor.rev, &[&typed_anchor])
                    .and_then(|mut found| found.pop())
                    .ok_or_else(|| {
                        ConflictError("the suggestion is for a revision that isn't here".into())
                    })?
                    .map_err(|e| ConflictError(not_located_message(&e, is_dirty)))?;
                (typed_anchor, found)
            };
            // A deletion that empties its line removes the line too, as `verso suggest
            // apply` does. The overlap pass below uses this widened span.
            let (found_start, found_end) =
                verso_core::edit::accept_span(&text, found.start, found.end, &replacement);

            let new_content = format!(
                "{}{}{}",
                &text[..found_start],
                replacement,
                &text[found_end..]
            );

            // Auto-commit: create a new revision so the accepted change is immediately
            // durable and visible through /api/doc (not just the working copy).
            // Note: the store writes below are not atomic — a failure mid-sequence
            // leaves the document in a partially mutated state. This mirrors the same
            // trade-off in `cmd_commit` and is acceptable until a write-ahead-log or
            // atomic rename strategy is introduced.
            let canonical = canon::canonicalize(&new_content);
            let content_hash = canon::content_hash(&canonical);

            let contributor = suggestion
                .get("contributor")
                .and_then(|c| c.as_str())
                .ok_or_else(|| anyhow::anyhow!("suggestion missing contributor field"))?
                .to_string();

            let now = crate::time::now_iso8601();
            let message = "accept suggestion";

            // An image can have changed since `locate_rejected` checked them.
            let checked_assets = match store.read_head()? {
                Some(head) if is_rejected => Some(crate::ops::collect_edited_assets(
                    store,
                    &content,
                    &canonical,
                    &store.read_revision(&head)?.assets,
                )?),
                _ => None,
            };

            // Before the document changes, as it fails on an unreadable
            // config.toml or contributors.jsonl.
            let accepter = match sender {
                Some(author) => author,
                None => resolve_author(store, identity)?,
            };
            register_author(store, &accepter)?;
            let accepter = accepter.contributor.id;

            // Determine the revision to attribute this accept to. Three cases:
            //   (a) HEAD exists and content changed  → new revision with HEAD as parent
            //   (b) HEAD exists but content unchanged → no-op; record at current HEAD
            //   (c) HEAD is null                     → create initial parentless revision
            let (new_rev_id, created_new_rev) = match store.read_head()? {
                Some(head) => {
                    let head_rev = store.read_revision(&head)?;
                    if head_rev.content_hash == content_hash {
                        // (b) No-op: write canonical form but skip creating a spurious revision.
                        crate::ops::replace_working_copy(store, Some(&content), &canonical)?;
                        (head, false)
                    } else {
                        // (a) Normal case: new revision with HEAD as parent.
                        let assets = match checked_assets {
                            Some(assets) => crate::cli::commit_collected_assets(store, assets)?,
                            None => crate::cli::commit_assets(store, &canonical, &head_rev.assets)?,
                        };
                        let rev_id = Revision::compute_id(
                            std::slice::from_ref(&head),
                            &contributor,
                            Some(message),
                            &content_hash,
                            &assets,
                        );
                        let rev = Revision {
                            rev_id: rev_id.clone(),
                            parents: vec![head],
                            contributor: contributor.clone(),
                            message: Some(message.to_string()),
                            content_hash: content_hash.clone(),
                            assets,
                            created_at: now.clone(),
                            session: None,
                        };
                        store.store_object(&content_hash, canonical.as_bytes())?;
                        store.store_revision(&rev)?;
                        crate::ops::replace_working_copy(store, Some(&content), &canonical)?;
                        store.write_head(&rev_id)?;
                        (rev_id, true)
                    }
                }
                None => {
                    // (c) No existing history: create an initial parentless revision.
                    let assets = crate::cli::commit_assets(store, &canonical, &[])?;
                    let rev_id = Revision::compute_id(
                        &[],
                        &contributor,
                        Some(message),
                        &content_hash,
                        &assets,
                    );
                    let rev = Revision {
                        rev_id: rev_id.clone(),
                        parents: vec![],
                        contributor: contributor.clone(),
                        message: Some(message.to_string()),
                        content_hash: content_hash.clone(),
                        assets,
                        created_at: now.clone(),
                        session: None,
                    };
                    store.store_object(&content_hash, canonical.as_bytes())?;
                    store.store_revision(&rev)?;
                    crate::ops::replace_working_copy(store, Some(&content), &canonical)?;
                    store.write_head(&rev_id)?;
                    (rev_id, true)
                }
            };

            let mut updated = suggestion.clone();
            if is_rejected {
                // Its other fields stay.
                if let serde_json::Value::Object(fields) = serde_json::to_value(&typed_anchor)? {
                    for (name, value) in fields {
                        updated["anchor"][name] = value;
                    }
                }
                updated["anchor_state"] = serde_json::json!("attached");
            }
            updated["status"] = serde_json::json!("accepted");
            updated["applied_at"] = serde_json::json!(now);
            updated["applied_in_rev"] = serde_json::json!(&new_rev_id);
            updated["accepted_by"] = serde_json::json!(accepter);
            updated["rejected_by"] = serde_json::Value::Null;
            updated["rejection_reason"] = serde_json::Value::Null;
            updated["last_modified"] = serde_json::json!(crate::time::next_last_modified(
                suggestion["last_modified"].as_str(),
                &now
            ));

            let line = serde_json::to_string(&updated)?;
            store.append_comment(&line)?;

            // Mark overlapping pending suggestions as not_applicable.
            let accepted = crate::ops::Accepted {
                id,
                anchor: &typed_anchor,
                replacement: &replacement,
                replaced: found_start..found_end,
            };
            for other in target.overlapping(&all, &accepted) {
                let mut na = other.clone();
                na["status"] = serde_json::json!("not_applicable");
                na["last_modified"] = serde_json::json!(crate::time::next_last_modified(
                    other["last_modified"].as_str(),
                    &now
                ));
                let na_line = serde_json::to_string(&na)?;
                store.append_comment(&na_line)?;
                let ws_msg = serde_json::json!({"type": "suggestion", "suggestion": na});
                doc.broadcast(ws_msg);
            }

            // Re-anchor remaining active comments and pending suggestions to the new revision.
            // Skip when no new revision was created (no-op case) to avoid unnecessary store churn.
            // Safe to call while holding write_lock: reanchor appends directly to the store
            // file without taking the document's locks.
            if created_new_rev {
                let parents = store.read_revision(&new_rev_id)?.parents;
                let old_head = parents.first().map(String::as_str);
                let new_head = (new_rev_id.as_str(), &canonical[..]);
                crate::cli::reanchor_comments(store, old_head, new_head, true)?;
            }

            Ok((updated, canonical, new_rev_id))
        })
    })?;

    let ws_msg = serde_json::json!({"type": "suggestion", "suggestion": updated});
    doc.broadcast(ws_msg);

    let doc_msg = serde_json::json!({"type": "doc", "content": canonical, "head": new_rev_id});
    doc.broadcast(doc_msg);

    Ok(Json(updated))
}

async fn reject_suggestion(
    Doc(doc): Doc,
    headers: HeaderMap,
    AxumPath(ItemPath { id }): AxumPath<ItemPath>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    let RejectBody { identity, reason } =
        RejectBody::from_optional_json(&headers, &body).map_err(invalid_body)?;
    let identity = request_identity(&headers, &identity)?;
    let store = &doc.store;
    let id = id.as_str();
    // Hold accept_lock to prevent a concurrent accept from writing over a rejection.
    let _accept_guard = doc.accept_lock.lock().await;
    // Hold write_lock to prevent interleaved append_comment calls (lock ordering:
    // accept_lock first, write_lock second).
    let _write_guard = doc.write_lock.lock().await;

    let updated = run_blocking_store(|| -> Result<serde_json::Value, AppError> {
        let _store_guard = store.lock()?;
        let all = store.read_comments()?;
        let suggestion = find_suggestion(&all, id)?;
        check_pending(suggestion)?;

        let now = crate::time::now_iso8601();
        let mut updated = suggestion.clone();
        updated["status"] = serde_json::json!("rejected");
        updated["rejected_by"] = serde_json::json!(resolve_and_register_author(store, &identity)?);
        updated["rejection_reason"] =
            serde_json::json!(objects::normalize_rejection_reason(reason.as_deref()));
        updated["last_modified"] = serde_json::json!(crate::time::next_last_modified(
            suggestion["last_modified"].as_str(),
            &now
        ));

        let line = serde_json::to_string(&updated)?;
        store.append_comment(&line)?;
        Ok(updated)
    })?;

    // Release write_lock before the websocket broadcast — the lock's purpose is to
    // serialize the check+append, not to hold across I/O that doesn't touch comments.jsonl.
    drop(_write_guard);

    let ws_msg = serde_json::json!({"type": "suggestion", "suggestion": updated});
    doc.broadcast(ws_msg);

    Ok(Json(updated))
}

async fn resolve_comment(
    Doc(doc): Doc,
    headers: HeaderMap,
    AxumPath(ItemPath { id }): AxumPath<ItemPath>,
    body: Bytes,
) -> Response {
    let identity = match BodyIdentity::from_optional_json(&headers, &body)
        .map_err(invalid_body)
        .and_then(|body| request_identity(&headers, &body))
    {
        Ok(identity) => identity,
        Err(e) => return e.into_response(),
    };
    let store = &doc.store;
    // Hold accept_lock to prevent a concurrent accept_suggestion from writing a
    // re-anchored copy of this comment between our read_comments and append_comment
    // (lock ordering: accept_lock first, write_lock second).
    let _accept_guard = doc.accept_lock.lock().await;
    let _write_guard = doc.write_lock.lock().await;

    let updated = match run_blocking_store(|| -> Result<serde_json::Value, Box<Response>> {
        let _store_guard = store
            .lock()
            .map_err(|e| Box::new(AppError(e).into_response()))?;
        let all = store
            .read_comments()
            .map_err(|e| Box::new(AppError(e).into_response()))?;

        let comment = all
            .iter()
            .find(|v| {
                v.get("id").and_then(|i| i.as_str()) == Some(id.as_str())
                    && v.get("type").and_then(|t| t.as_str()) == Some("comment")
            })
            .cloned()
            .ok_or_else(|| {
                Box::new(
                    (
                        StatusCode::NOT_FOUND,
                        Json(serde_json::json!({"error": "comment not found"})),
                    )
                        .into_response(),
                )
            })?;

        let status = comment.get("status").and_then(|s| s.as_str()).unwrap_or("");

        // Already resolved — no-op.
        if status == "resolved" {
            return Err(Box::new(Json(comment).into_response()));
        }

        // Only active comments can be resolved; deleted or otherwise non-active
        // comments return 409 to avoid inconsistent state.
        if status != "active" {
            return Err(Box::new(
                (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({
                        "error": format!("comment has status {:?} and cannot be resolved", status),
                    })),
                )
                    .into_response(),
            ));
        }

        let contributor_id = resolve_and_register_author(store, &identity)
            .map_err(|e| Box::new(AppError(e).into_response()))?;

        let now = crate::time::now_iso8601();
        let mut updated = comment.clone();
        updated["status"] = serde_json::json!("resolved");
        updated["resolved_at"] = serde_json::json!(now);
        updated["resolved_by"] = serde_json::json!(contributor_id);
        updated["last_modified"] = serde_json::json!(crate::time::next_last_modified(
            comment["last_modified"].as_str(),
            &now
        ));

        let line = serde_json::to_string(&updated)
            .map_err(|e| Box::new(AppError(anyhow::anyhow!(e)).into_response()))?;

        store
            .append_comment(&line)
            .map_err(|e| Box::new(AppError(e).into_response()))?;

        Ok(updated)
    }) {
        Ok(u) => u,
        Err(resp) => return *resp,
    };

    // Release both locks before the websocket broadcast — their purpose is to
    // serialize the check+append, not to hold across I/O that doesn't touch
    // comments.jsonl.
    drop(_write_guard);
    drop(_accept_guard);

    let ws_msg = serde_json::json!({"type": "comment", "comment": updated});
    doc.broadcast(ws_msg);

    Json(updated).into_response()
}

// ---------------------------------------------------------------------------
// REST handlers — workspace
// ---------------------------------------------------------------------------

/// `GET /api/workspace`: every served document. Empty when serving a single
/// document, which is how the UI tells there is no list to show.
async fn get_workspace(
    State(registry): State<Arc<DocRegistry>>,
) -> Result<Json<Vec<WorkspaceDocEntry>>, AppError> {
    let entries = spawn_blocking(move || -> Result<Vec<WorkspaceDocEntry>> {
        let is_daemon = registry.scope == ServeScope::Daemon;
        let mut entries: Vec<WorkspaceDocEntry> = Vec::new();

        for doc in registry.workspace_docs()? {
            let content = match doc.store.read_working_copy() {
                // One unreadable file must not hide the user's other documents.
                Err(_) if is_daemon => String::new(),
                content => content?,
            };
            entries.push(WorkspaceDocEntry {
                local_id: doc.local_id.clone(),
                path: doc.path.clone(),
                title: document_api::title(&doc.store, &content),
                filename: document_api::filename(&doc.store),
                default: registry.is_default(&doc),
            });
        }

        Ok(entries)
    })
    .await?;
    Ok(Json(entries))
}

// ---------------------------------------------------------------------------
// Shared response builders
// ---------------------------------------------------------------------------

fn build_doc_response(doc: &DocRuntime) -> Result<DocResponse> {
    let want = Selection {
        content: true,
        title: true,
        ..Selection::default()
    };
    run_blocking_store(|| {
        // An unreadable config means no configured author here, and the write
        // handlers fail. The page only says that they did, so say why on
        // stderr.
        let author = ok_or_warn(find_author(&doc.store))
            .flatten()
            .map(|found| doc_author(&doc.store, found));
        let state = document_api::read_document(doc, want)?;
        Ok(DocResponse {
            local_id: state.id,
            path: doc.path.clone(),
            content: state.content.expect("asked for"),
            head: state.head,
            filename: state.filename,
            title: state.title.expect("asked for"),
            author,
        })
    })
}

fn build_revisions_response(store: &Store) -> Result<Vec<RevisionResponse>> {
    run_blocking_store(|| {
        let _guard = store.read_lock()?;
        let walk = Walk::from_head(store.read_head()?.as_deref());
        let revisions = document_api::walk_revisions(store, &walk)?;
        Ok(revisions.into_iter().map(Into::into).collect())
    })
}

// ---------------------------------------------------------------------------
// WebSocket
// ---------------------------------------------------------------------------

async fn ws_handler(Doc(doc): Doc, ws: WebSocketUpgrade) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, doc))
}

async fn handle_ws(mut socket: WebSocket, doc: Arc<DocRuntime>) {
    use axum::extract::ws::Message;

    // Held while the socket is open. Started before `connected` is sent, so a
    // client that refetches on it misses no change on disk.
    let _watch = run_blocking_store(|| doc.watch_while_open());

    if doc.changes.is_some() {
        // Makes it one of the most recently used, which the daemon syncs.
        let id = doc.local_id.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(e) = index::mark_opened(&id) {
                eprintln!("warning: could not update the document index: {e:#}");
            }
        });
    }

    // Subscribe first: a client that refetches on `connected` then misses nothing.
    let mut rx = doc.tx.subscribe();

    // Send connected event
    let _ = socket
        .send(Message::Text(
            serde_json::json!({"type": "connected"}).to_string().into(),
        ))
        .await;

    loop {
        tokio::select! {
            msg = rx.recv() => {
                match msg {
                    Ok(text) if text == WS_CLOSE => break,
                    Ok(text) => {
                        if socket.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(_)) => {} // ignore client messages
                    _ => break,
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Sync status endpoint & background task
// ---------------------------------------------------------------------------

/// Flat JSON response for `GET /api/sync-status`. Intended as a cheap polling signal for programmatic clients.
#[derive(Debug, Clone, Serialize)]
struct SyncStatusResponse {
    enabled: bool,
    local_head: Option<String>,
    remote_head: Option<String>,
    state: &'static str,
    last_synced_at: Option<String>,
    error: Option<String>,
}

async fn get_sync_status(Doc(doc): Doc) -> impl IntoResponse {
    let local_head = run_blocking_store(|| doc.store.read_head());
    let status = document_api::sync_status(&doc, local_head).await;
    Json(SyncStatusResponse {
        enabled: status.enabled,
        local_head: status.local_head,
        remote_head: status.remote_head,
        state: match status.state {
            SyncStatusState::Disabled => "disabled",
            SyncStatusState::Synced => "synced",
            SyncStatusState::Ahead => "ahead",
            SyncStatusState::Behind => "behind",
            SyncStatusState::Conflict => "conflict",
            SyncStatusState::Error => "error",
        },
        last_synced_at: status.last_synced_at,
        error: status.error,
    })
}

/// Spawn the background sync task. It syncs the document with the configured
/// remote ([`crate::sync::sync_document_with`], the daemon's sync) on an interval
/// and after each commit, and broadcasts `sync:merged` events to WebSocket
/// clients when that moves HEAD.
///
/// `start` runs this for the default document only, in every mode. When several documents are
/// served, each may have its own remote (or none): sync each of the others with
/// `verso push`/`verso pull`, or serve it alone with `--sync`.
///
/// If no remote is configured, the task emits a warning and exits;
/// `DocRuntime.sync` is left in the `Disabled` state so `/api/sync-status`
/// reports that sync did not start.
async fn start_sync_task(
    doc: &Arc<DocRuntime>,
    cfg: SyncConfig,
    head_changed_rx: tokio::sync::mpsc::Receiver<()>,
    head_changed_tx: tokio::sync::mpsc::Sender<()>,
) {
    let store = doc.store.clone();
    let interval = cfg.interval;

    // Fast path: resolve the remote synchronously so we can warn before starting
    // the background task when no remote is configured. This matches the
    // acceptance criteria: "prints a warning and starts without syncing".
    let (remote_name, remote_url, doc_id) = match resolve_default_remote(&store) {
        Some(remote) => remote,
        None => {
            eprintln!(
                "warning: --sync was passed but no remote is configured \
                 (run `verso share` or `verso remote add` first) — starting without sync"
            );
            *doc.sync.write().await = SyncStatus::Disabled {
                reason: Some("no remote configured".to_string()),
            };
            return;
        }
    };

    // A remote with no doc_id has no document to sync with. Every
    // sync would fail the same way, so say so once instead.
    if doc_id.is_empty() {
        let err = crate::cli::push_missing_doc_id_error(&store, &remote_name, &remote_url);
        eprintln!(
            "warning: --sync was passed but {} — starting without sync",
            err
        );
        *doc.sync.write().await = SyncStatus::Disabled {
            reason: Some(format!("remote '{}' has no doc_id", remote_name)),
        };
        return;
    }

    eprintln!(
        "sync: polling remote '{}' ({}) every {}",
        remote_name,
        redact_url_userinfo(&remote_url),
        format_interval(interval)
    );

    *doc.sync.write().await = SyncStatus::Idle {
        interval_millis: duration_millis(interval),
        last_sync_at: None,
        last_event: None,
    };
    if store
        .read_config()
        .is_ok_and(|c| !c.auto_push(&remote_name))
    {
        eprintln!("sync: auto_push is off, so commits stay local until you run `verso push`");
    }

    // Sync once on startup, so local revisions ahead of the remote get pushed
    // without waiting for the next commit.
    let _ = head_changed_tx.try_send(());
    tokio::spawn(run_sync_loop(
        doc.clone(),
        remote_name,
        interval,
        head_changed_rx,
    ));
}

/// Sync `doc` every `interval`, and when `head_changed_rx` says HEAD changed.
/// Ends if the document was deleted from the remote, or the remote was removed
/// from its config, as `verso unshare` does.
async fn run_sync_loop(
    doc: Arc<DocRuntime>,
    remote_name: String,
    interval: std::time::Duration,
    mut head_changed_rx: tokio::sync::mpsc::Receiver<()>,
) {
    let mut ticker = tokio::time::interval(interval);
    // If a sync takes longer than `interval` (e.g. slow remote on a short
    // interval), delay the next tick instead of bursting.
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip the immediate first tick: startup has its own signal.
    ticker.tick().await;
    let mut progress = SyncProgress::default();
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            Some(()) = head_changed_rx.recv() => {
                // Debounce: the watcher can fire several times for one
                // commit (HEAD + objects). A signal that arrives during the
                // sync below starts another, so no revision is missed.
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                while head_changed_rx.try_recv().is_ok() {}
            }
        }
        sync_once(&doc, &remote_name, interval, &mut progress).await;
        if progress.is_stopped {
            return;
        }
    }
}

/// What the sync loop remembers from one sync to the next.
#[derive(Default)]
struct SyncProgress {
    /// Asset files the last sync couldn't write.
    asset_retry: Option<crate::sync::AssetRetry>,
    /// The document's own author when a sync last succeeded: the
    /// `pushed_author` of [`crate::sync::SyncOptions`].
    author: Option<(String, String)>,
    /// Why the last sync was held back, so that is logged once, not on every
    /// poll.
    held: Option<String>,
    /// No other sync can work.
    is_stopped: bool,
}

/// Sync `doc` with its remote, and record and broadcast the outcome.
///
/// Takes `write_lock` to apply what was fetched and announce it, so a save's
/// `doc` message can't go out after a newer revision's: clients apply them
/// without checking ancestry. Not during the network requests, which would
/// block edits in the browser.
async fn sync_once(
    doc: &DocRuntime,
    remote_name: &str,
    interval: std::time::Duration,
    progress: &mut SyncProgress,
) {
    use crate::sync::{self, SyncOptions, SyncState};

    let options = SyncOptions {
        asset_retry: progress.asset_retry.clone(),
        pushed_author: progress.author.clone(),
        write_lock: Some(&doc.write_lock),
        local_id: None,
    };
    let mut remote_head = None;
    let mut last_event = "no change".to_string();
    // Announced as soon as HEAD moves, not after the push: a page would
    // otherwise first hear of the merge from the file watcher, and the push
    // can be slow or fail.
    let on_applied = |report: &sync::SyncReport| {
        remote_head = Some(report.remote_head.clone());
        progress.asset_retry = report.asset_retry.clone();
        if let Some(summary) = doc.announce_sync(report) {
            eprintln!("sync: {summary}");
            let file = doc.store.working_copy_path();
            eprint!("{}", sync::describe_discarded(&report.discarded, &file));
            last_event = summary;
        }
    };
    let result = sync::sync_document_with(&doc.store, remote_name, options, on_applied).await;
    let interval_millis = duration_millis(interval);
    let last_sync_at = Some(crate::time::now_iso8601());
    if let Ok(report) = &result {
        remote_head = Some(report.remote_head.clone());
        // A sync that was held back didn't push.
        if report.state == SyncState::Synced {
            progress.author = report.author.clone();
        }
    }
    if let Some(head) = remote_head {
        *doc.remote_head.lock().await = head;
    }
    let status = match result {
        Ok(report) => {
            if report.pushed {
                let head = report.remote_head.as_deref().unwrap_or_default();
                eprintln!("sync: pushed to '{remote_name}' (head: {})", abbrev(head));
            }
            if report.message != progress.held {
                if let Some(message) = &report.message {
                    eprintln!("sync: not merging the remote's changes: {message}");
                }
                progress.held = report.message.clone();
            }
            SyncStatus::after(&report, interval_millis, last_sync_at, Some(last_event))
        }
        Err(e) if e.is::<crate::cli::DocumentDeleted>() => {
            eprintln!("sync: stopped: {}. {RESTART}", crate::cli::DocumentDeleted);
            progress.is_stopped = true;
            SyncStatus::Stopped {
                reason: format!("{DELETED_REASON}. {RESTART}"),
            }
        }
        Err(_) if is_remote_gone(&doc.store, remote_name) => {
            let reason =
                format!("the remote '{remote_name}' was removed from the document. {RESTART}");
            eprintln!("sync: stopped: {reason}");
            progress.is_stopped = true;
            SyncStatus::Stopped { reason }
        }
        Err(e) => {
            // Log the full chained error for operators, but only expose a
            // sanitized message on /api/sync-status: the underlying reqwest
            // errors often embed the remote URL (and, for basic auth,
            // credentials).
            eprintln!("sync: failed: {e:#}");
            let kind = if sync::is_push_failure(&e) {
                SyncErrorKind::Push
            } else {
                SyncErrorKind::Poll
            };
            SyncStatus::Error {
                interval_millis,
                last_sync_at,
                message: sanitize_sync_error(kind),
            }
        }
    };
    *doc.sync.write().await = status;
}

/// Why a deleted document isn't synced, for its page.
/// The sync loop has ended, so it doesn't notice a new remote.
const RESTART: &str = "If you share it again, restart `verso serve` to sync it";

const DELETED_REASON: &str =
    "the document was deleted from its server. This copy and its history stay here";

fn is_remote_gone(store: &Store, name: &str) -> bool {
    let config = store.read_config();
    config.is_ok_and(|config| !config.remotes.contains_key(name))
}

/// What a sync did to HEAD, in a line. `None` if it didn't move.
fn head_change_summary(report: &crate::sync::SyncReport) -> Option<String> {
    use crate::sync::HeadChange;

    let head = abbrev(report.head.as_deref().unwrap_or_default());
    match report.change {
        HeadChange::Unchanged => None,
        HeadChange::FastForward => Some(format!("fast-forwarded to {head}")),
        HeadChange::Merge => {
            let mut settled = Vec::new();
            if report.discarded.iter().any(|d| d.whole_document) {
                settled.push("the whole document".to_string());
            } else if report.lww_count() > 0 {
                settled.push(format!("{} edit(s)", report.lww_count()));
            }
            if report.asset_conflict_count > 0 {
                settled.push(format!("{} asset file(s)", report.asset_conflict_count));
            }
            let mut summary = format!("auto-merged the remote's changes as {head}");
            if !settled.is_empty() {
                summary.push_str(&format!(
                    " ({} settled by last-writer-wins)",
                    settled.join(" and ")
                ));
            }
            Some(summary)
        }
    }
}

fn abbrev(rev: &str) -> &str {
    rev.get(..12).unwrap_or(rev)
}

/// Pick the remote to sync against. Prefers "origin" if present, otherwise
/// the lexicographically smallest remote name. Returns `(name, url)`, or
/// `None` if no remotes are configured.
fn resolve_default_remote(store: &Store) -> Option<(String, String, String)> {
    default_remote(&store.read_config().ok()?)
}

/// [`resolve_default_remote`], from a document's config.
pub(crate) fn default_remote(
    config: &verso_core::store::Config,
) -> Option<(String, String, String)> {
    if config.remotes.is_empty() {
        return None;
    }
    let name = if config.remotes.contains_key("origin") {
        "origin".to_string()
    } else {
        config.remotes.keys().min().cloned()?
    };
    let remote = config.remotes.get(&name)?;
    Some((name, remote.url.clone(), remote.doc_id.clone()))
}

/// Format a duration for human-friendly display in the startup log. Sub-second
/// intervals render as milliseconds instead of being rounded down to "0s".
fn format_interval(d: std::time::Duration) -> String {
    if d.as_secs() == 0 {
        format!("{}ms", d.as_millis())
    } else {
        format!("{}s", d.as_secs())
    }
}

/// An auto-merge commit, built but not yet stored.
pub(crate) struct PreparedMerge {
    pub(crate) revision: verso_core::objects::Revision,
    /// The merged text, canonical. Its object is not stored yet either.
    pub(crate) canonical: String,
    /// What last-writer-wins discarded from the text, if anything.
    pub(crate) discarded: Option<crate::sync::DiscardedText>,
    /// Asset files both sides changed differently, settled by
    /// last-writer-wins: the later revision's bytes are kept.
    pub(crate) asset_conflicts: usize,
}

/// Build the `verso-merge` commit of `local_head`, whose text is `local`
/// (canonical), and `remote_head`, under the store's `[merge]` config.
/// Writes nothing. `None` if the histories are unrelated.
pub(crate) fn prepare_auto_merge(
    store: &Store,
    local_head: &str,
    remote_head: &str,
    local: &str,
) -> Result<Option<PreparedMerge>> {
    use verso_core::canon;
    use verso_core::merge;
    use verso_core::objects::Revision;

    let Some(base_id) = verso_core::graph::merge_base_with(
        local_head,
        remote_head,
        verso_core::graph::store_parents(store),
    )?
    else {
        return Ok(None);
    };
    let head_rev = store.read_revision(local_head)?;
    let base_rev = store.read_revision(&base_id)?;
    let base_content = String::from_utf8(store.read_object(&base_rev.content_hash)?)?;
    let remote_rev = store.read_revision(remote_head)?;
    let right_content = String::from_utf8(store.read_object(&remote_rev.content_hash)?)?;

    let auto_resolve = store.read_config()?.merge.auto_resolve;

    let (merged, stats) = merge::three_way_merge_with_auto_resolve(
        &base_content,
        local,
        &right_content,
        local_head,
        remote_head,
        &head_rev.created_at,
        &remote_rev.created_at,
        auto_resolve,
    );

    let canonical = canon::canonicalize(&merged);
    let content_hash = canon::content_hash(&canonical);

    let mut parents = vec![local_head.to_string(), remote_head.to_string()];
    parents.sort();
    let (assets, asset_stats) = merge::merge_revision_assets(
        &canonical,
        &base_rev.assets,
        &head_rev.assets,
        &remote_rev.assets,
        local_head,
        remote_head,
        &head_rev.created_at,
        &remote_rev.created_at,
    );
    let rev_id = Revision::compute_id(
        &parents,
        "verso-merge",
        Some("auto-merge"),
        &content_hash,
        &assets,
    );
    let created_at = crate::time::merge_timestamp(&[
        head_rev.created_at.as_str(),
        remote_rev.created_at.as_str(),
    ]);
    Ok(Some(PreparedMerge {
        revision: Revision {
            rev_id,
            parents,
            contributor: "verso-merge".to_string(),
            message: Some("auto-merge".to_string()),
            content_hash,
            assets,
            created_at,
            session: None,
        },
        canonical,
        discarded: crate::sync::DiscardedText::from_stats(&stats),
        asset_conflicts: asset_stats.conflicts,
    }))
}

// ---------------------------------------------------------------------------
// File watcher
// ---------------------------------------------------------------------------

/// One served document, as the file watcher sees it.
struct WatchedDoc {
    doc: Arc<DocRuntime>,
    /// The working copy, store directory, and `HEAD` file, each under the
    /// document root as given and with symlinks resolved. notify may report
    /// either form (FSEvents reports `/private/var` for `/var` on macOS), so
    /// event paths are matched against both.
    /// Also holds the working copy's resolved target when it is a symlink:
    /// writes through `demo.md -> source.md` are reported for `source.md`.
    working_copies: Vec<PathBuf>,
    /// The symlink target's directory, when the working copy links outside
    /// its own directory, so writes there are seen too.
    wc_target_dir: Option<PathBuf>,
    verso_dirs: Vec<PathBuf>,
    heads: Vec<PathBuf>,
    /// `comments.jsonl` (which holds suggestions too), in each form above.
    review_logs: Vec<PathBuf>,
}

impl WatchedDoc {
    fn new(doc: Arc<DocRuntime>) -> Self {
        let store = &doc.store;
        let given = std::path::absolute(&store.root).unwrap_or_else(|_| store.root.clone());
        let mut roots = vec![given.clone()];
        if let Ok(resolved) = std::fs::canonicalize(&given) {
            if resolved != given {
                roots.push(resolved);
            }
        }
        let wc_name = format!("{}.md", store.stem);
        let verso_dir = store.verso_dir();
        let verso_name = verso_dir.file_name().unwrap_or_default();
        let mut verso_dirs: Vec<PathBuf> = roots.iter().map(|r| r.join(verso_name)).collect();
        // The store directory may itself be a symlink, which
        // `Store::open_for_file` accepts; resolving the root alone misses it.
        if let Ok(resolved) = std::fs::canonicalize(&verso_dir) {
            if !verso_dirs.contains(&resolved) {
                verso_dirs.push(resolved);
            }
        }
        let mut working_copies: Vec<PathBuf> = roots.iter().map(|r| r.join(&wc_name)).collect();
        let mut wc_target_dir = None;
        if let Ok(target) = std::fs::canonicalize(store.working_copy_path()) {
            if !working_copies.contains(&target) {
                wc_target_dir = target
                    .parent()
                    .filter(|d| !roots.iter().any(|r| r == d))
                    .map(Path::to_path_buf);
                working_copies.push(target);
            }
        }
        WatchedDoc {
            working_copies,
            wc_target_dir,
            heads: verso_dirs.iter().map(|d| d.join("HEAD")).collect(),
            review_logs: verso_dirs
                .iter()
                .map(|d| d.join("comments.jsonl"))
                .collect(),
            verso_dirs,
            doc,
        }
    }

    /// Whether `path` is this document's working copy or inside its store.
    /// Excludes the store's advisory `lock` file and atomic-write temp files
    /// so lock acquisition and atomic renames do not trigger spurious reloads.
    fn owns(&self, path: &Path) -> bool {
        if self.working_copies.iter().any(|p| p == path) {
            return true;
        }
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if is_store_noise(name) {
                return false;
            }
        }
        self.verso_dirs.iter().any(|d| path.starts_with(d))
    }

    /// Whether `path` is this document's `HEAD` file.
    fn is_head(&self, path: &Path) -> bool {
        self.heads.iter().any(|p| p == path)
    }

    /// Whether `path` is the file holding this document's comments and
    /// suggestions.
    fn is_review_log(&self, path: &Path) -> bool {
        self.review_logs.iter().any(|p| p == path)
    }
}

/// A document's text and `HEAD`. While another process holds the store's lock
/// this waits, but without blocking for long, so the server can stop.
async fn read_snapshot(store: &Store) -> Result<(String, Option<String>)> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let read = run_blocking_store(|| {
            let _guard = crate::catalog::lock_briefly(store)?;
            Ok((store.read_working_copy()?, store.read_head().ok().flatten()))
        });
        match read {
            Err(e) if crate::catalog::is_held(&e) && std::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            read => return read,
        }
    }
}

/// Watch every served document for as long as the server runs. See
/// [`watch_docs`].
fn start_watcher(
    registry: &Arc<DocRegistry>,
    head_changed_tx: Option<tokio::sync::mpsc::Sender<()>>,
) -> Result<()> {
    let docs = registry.list().into_iter().map(WatchedDoc::new).collect();
    let default = registry.default_doc().cloned();
    watch_docs(docs, default, head_changed_tx, registry.watcher())?;
    Ok(())
}

/// Watch each document's working copy and store, and broadcast a `doc` message
/// to the clients of each document an event touches, plus a `review` message
/// when its comments or suggestions changed (a CLI `comment`, `suggest`, or
/// `pull`, which the routes never see), so open pages refetch them. Aborting
/// the returned task stops the watch; dropping its handle doesn't.
///
/// Also returns whether every document is fully watched, which can change.
///
/// `head_changed_tx` is signalled when the default document's HEAD changes.
/// `--sync` covers the default document only, so other documents' commits
/// never trigger a push.
fn watch_docs(
    docs: Vec<WatchedDoc>,
    default: Option<Arc<DocRuntime>>,
    head_changed_tx: Option<tokio::sync::mpsc::Sender<()>>,
    watcher: &Arc<DirWatcher>,
) -> Result<(tokio::task::JoinHandle<()>, Arc<AtomicBool>)> {
    let is_default =
        move |doc: &Arc<DocRuntime>| default.as_ref().is_some_and(|d| Arc::ptr_eq(d, doc));
    let mut events = watcher.subscribe();

    // Each store, plus each working copy's directory. Only what is directly
    // in them: a store's `HEAD` and logs are, and its objects don't matter
    // until those change.
    // Only the default document's store watch is required: a large workspace
    // can exhaust the OS watch limit (inotify), and losing live refresh for
    // the others shouldn't stop the server. The default document goes first,
    // and each document's directory is watched right after its store, so the
    // default document is fully covered before any optional watch is added.
    let mut order: Vec<usize> = (0..docs.len()).collect();
    order.sort_by_key(|i| !is_default(&docs[*i].doc));
    let mut has_all_dirs = true;
    // Taken before watching: a change meanwhile is noticed later.
    let mut stamps: Vec<Stamp> = docs.iter().map(|w| Stamp::of(&w.doc.store)).collect();
    let mut stores: Vec<Option<DirWatch>> = docs.iter().map(|_| None).collect();
    let mut dirs: HashMap<PathBuf, DirWatch> = HashMap::new();
    for i in order {
        let watched = &docs[i];
        let verso_dir = watched.doc.store.verso_dir();
        match watcher.watch(&verso_dir) {
            Ok(watch) => stores[i] = Some(watch),
            Err(e) if is_default(&watched.doc) => return Err(e.into()),
            Err(e) => {
                eprintln!(
                    "warning: not watching {} for live refresh: {e}",
                    verso_dir.display()
                );
            }
        }
        let wc_parent = watched
            .doc
            .store
            .working_copy_path()
            .parent()
            .map(Path::to_path_buf);
        for dir in wc_parent.into_iter().chain(watched.wc_target_dir.clone()) {
            if dirs.contains_key(&dir) {
                continue;
            }
            match watcher.watch(&dir) {
                Ok(watch) => {
                    dirs.insert(dir, watch);
                }
                Err(_) => has_all_dirs = false,
            }
        }
    }

    let is_complete = has_all_dirs && stores.iter().all(Option::is_some);
    let is_complete = Arc::new(AtomicBool::new(is_complete));
    let still_complete = is_complete.clone();
    let watcher = watcher.clone();
    let task = tokio::spawn(async move {
        // Watched for as long as this runs.
        let _dirs = dirs;
        while let Some(first) = events.recv().await {
            let mut touched = vec![false; docs.len()];
            let mut review_touched = vec![false; docs.len()];
            let mut head_changed = false;
            let mut rescan = false;
            let mut note = |ev: &notify::Event| {
                rescan |= ev.need_rescan();
                for path in &ev.paths {
                    for (i, watched) in docs.iter().enumerate() {
                        if watched.owns(path) {
                            touched[i] = true;
                            if watched.is_review_log(path) {
                                review_touched[i] = true;
                            }
                            if watched.is_head(path) && is_default(&watched.doc) {
                                head_changed = true;
                            }
                        }
                    }
                }
            };
            note(&first);

            // Debounce: drain events for 100ms
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            while let Ok(ev) = events.try_recv() {
                note(&ev);
            }
            if rescan {
                // Events may have been lost, so look for what they'd be about.
                for (i, watched) in docs.iter().enumerate() {
                    let now = Stamp::of(&watched.doc.store);
                    touched[i] |= now != stamps[i];
                    review_touched[i] |= now.review_log() != stamps[i].review_log();
                    head_changed |= now.head() != stamps[i].head() && is_default(&watched.doc);
                }
            }

            // Signal the sync task on HEAD changes (new revision committed or
            // merge commit from the sync task). Non-blocking: if the channel
            // is full, a sync is already queued — dropping this signal is
            // fine because the queued sync will pick up the latest HEAD.
            if head_changed {
                if let Some(push_tx) = &head_changed_tx {
                    let _ = push_tx.try_send(());
                }
            }

            for (i, watched) in docs.iter().enumerate().filter(|(i, _)| touched[*i]) {
                let doc = &watched.doc;
                // `unpack --force` replaces the store's directory, and a watch
                // can stay with the old one (inotify's does).
                let dir = doc.store.verso_dir();
                let now = Stamp::of(&doc.store);
                if rescan {
                    // A write since the comparison above may have no event.
                    review_touched[i] |= now.review_log() != stamps[i].review_log();
                }
                stamps[i] = now;
                // Also tries again when that failed before.
                let is_watched = stores[i].as_ref().is_some_and(DirWatch::is_current);
                if dir.exists() && !is_watched {
                    // Anything may have changed before it is watched again.
                    review_touched[i] = true;
                    // HEAD too, and a store moved here whole has no event for it.
                    if is_default(doc) {
                        if let Some(push_tx) = &head_changed_tx {
                            let _ = push_tx.try_send(());
                        }
                    }
                    match watcher.watch(&dir) {
                        Ok(watch) => {
                            stores[i] = Some(watch);
                            let is_complete = has_all_dirs && stores.iter().all(Option::is_some);
                            still_complete.store(is_complete, Ordering::Relaxed);
                        }
                        Err(_) if stores[i].is_none() => {}
                        Err(e) => {
                            stores[i] = None;
                            eprintln!(
                                "warning: not watching {} for live refresh: {e}",
                                dir.display()
                            );
                            still_complete.store(false, Ordering::Relaxed);
                            if doc.changes.is_some() {
                                // Has `documentEvents` subscribe again, and fail.
                                let _ = doc.tx.send(WS_CLOSE.to_string());
                            }
                        }
                    }
                }
                let snapshot = read_snapshot(&doc.store).await;
                if let Ok((content, head)) = snapshot {
                    let msg = serde_json::json!({
                        "type": "doc",
                        "content": content,
                        "head": head,
                    });
                    doc.broadcast(msg);
                }
                // The routes' own writes land here too and already sent their
                // `comment`/`suggestion` message; the extra refetch is harmless.
                if review_touched[i] {
                    let msg = serde_json::json!({"type": "review"});
                    doc.broadcast(msg);
                }
            }
        }
    });
    Ok((task, is_complete))
}

// ---------------------------------------------------------------------------
// SPA serving
// ---------------------------------------------------------------------------

fn guess_mime(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "application/javascript",
        Some("mjs") => "application/javascript",
        Some("css") => "text/css",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        _ => "application/octet-stream",
    }
}

/// Policy for a document's files that a browser would run: no script, and an
/// origin of their own.
const SANDBOX_CSP: &str = "default-src 'none'; img-src data:; style-src 'unsafe-inline'; sandbox";

/// Respond with a file that belongs to a document. It may come from someone
/// else, so HTML, SVG and anything unknown is sandboxed: opened directly, its
/// script would otherwise run in this server's origin and could use the API.
/// Raster images and PDFs run nothing, and a sandbox would stop Chrome's PDF
/// viewer.
fn document_file_response(mime: &'static str, bytes: Vec<u8>) -> Response {
    let passive =
        mime == "application/pdf" || (mime.starts_with("image/") && mime != "image/svg+xml");
    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if !passive {
        builder = builder.header(header::CONTENT_SECURITY_POLICY, SANDBOX_CSP);
    }
    builder.body(axum::body::Body::from(bytes)).unwrap()
}

async fn serve_asset(
    AxumPath(path): AxumPath<String>,
    uri: axum::http::Uri,
    State(registry): State<Arc<DocRegistry>>,
) -> Response {
    // The embedded UI's JS and CSS share the /assets/ prefix, and win: a
    // document from someone else could otherwise ship a file named like the
    // app's script and have it run as the app. The app never asks with `rev`.
    let doc = registry.default_doc();
    let path_in_doc = format!("assets/{path}");
    let asset = match doc {
        Some(doc) => revision_asset(&doc.store, &uri, &path_in_doc),
        // No document's assets are here, so no revision's are.
        None => named_revision(&uri).transpose().map(|rev| {
            let rev = rev?;
            let message = format!("revision {rev}: no document has its files at this address");
            Err(NotFoundError(message).into())
        }),
    };
    if let Some(asset) = asset {
        return asset.unwrap_or_else(|e| AppError(e).into_response());
    }
    let embedded = UI_DIST.get_file(format!("assets/{path}")).is_some();
    if !embedded {
        if let Some(doc) = doc {
            if let Some(response) = try_serve_doc_asset(&path, &doc.store).await {
                return response;
            }
        }
    }
    serve_spa_files(uri).await
}

/// The file at `path`, relative to the document's directory, as the revision that
/// `uri` names recorded it (protocol §5.6), or `None` if `uri` names none. That
/// revision's asset list decides, not `assets_dirs` or what is on disk now, and
/// the file comes from the store's blobs. An error if there is none: the caller
/// must not send the file on disk instead.
fn revision_asset(store: &Store, uri: &axum::http::Uri, path: &str) -> Option<Result<Response>> {
    let rev = named_revision(uri).transpose()?;
    // No lock, as for files on disk (see `configured_assets_dirs`): revisions and
    // blobs are never changed, only added or removed.
    let read = |rev: String| -> Result<Response> {
        let mut rev = resolve_revision(store, &rev)?;
        // Which entry counts if two are for the same file (spec §23.3).
        rev.assets = without_dot_segments(&rev.assets);
        let not_found = |what| NotFoundError(format!("revision {}: {what}: {path}", rev.rev_id));
        let entry = match rev.assets.iter().find(|a| is_same_path(&a.path, path)) {
            None => undecoded_entry(store, &rev, path)?,
            entry => entry,
        };
        let asset = entry.ok_or_else(|| not_found("no such file"))?;
        // Checked, as a blob can be damaged or only half written.
        let is_intact = |bytes: &Vec<u8>| objects::compute_asset_hash(bytes).0 == asset.hash;
        let bytes = store.read_asset_blob(&asset.hash).ok().filter(is_intact);
        let bytes = bytes.ok_or_else(|| not_found("the file isn't in this copy"))?;
        let rev_id = [(REVISION_HEADER, rev.rev_id.clone())];
        Ok((rev_id, document_file_response(guess_mime(path), bytes)).into_response())
    };
    Some(rev.and_then(|rev| run_blocking_store(|| read(rev))))
}

/// Whether two paths are the same without `.` segments. Browsers drop them from
/// addresses, but other clients may not.
fn is_same_path(a: &str, b: &str) -> bool {
    fn segments(path: &str) -> impl Iterator<Item = &str> {
        path.split('/').filter(|segment| *segment != ".")
    }
    segments(a).eq(segments(b))
}

/// What `rev` recorded for `path` if a `commit` from before v0.1.0 made it. That
/// didn't decode percent-encoding: for `![](assets/a%20b.png)` it recorded a file
/// with that very name, and `path` is `assets/a b.png`.
fn undecoded_entry<'a>(
    store: &Store,
    rev: &'a Revision,
    path: &str,
) -> Result<Option<&'a objects::AssetEntry>> {
    let is_undecoded = |entry: &&objects::AssetEntry| {
        let decoded = percent_encoding::percent_decode_str(&entry.path).decode_utf8();
        decoded.is_ok_and(|decoded| is_same_path(&decoded, path))
    };
    let mut entries = rev.assets.iter().filter(is_undecoded).peekable();
    if entries.peek().is_none() {
        return Ok(None);
    }
    // Now, `![](assets/a%2520b.png)` records the same path. Then the entry is
    // for that image, and not for the requested one.
    let content = store.read_object(&rev.content_hash)?;
    let shown = references(std::str::from_utf8(&content)?);
    Ok(entries.find(|entry| !shown.contains(&entry.path)))
}

/// Whether joining `path` to a directory can give a path elsewhere on Windows, as
/// with `\\host\x.png`. Even looking for that file would contact the other computer.
fn names_another_place(path: &str) -> bool {
    cfg!(windows) && path.contains('\\')
}

async fn try_serve_doc_asset(path: &str, store: &Store) -> Option<Response> {
    // For `assets//x.png`, which a revision can record. `/x.png` is absolute.
    let path = path.trim_start_matches('/');
    if names_another_place(path) {
        return None;
    }
    let assets_dir = store.assets_dirs().ok()?.into_iter().next()?;

    // Verify the configured assets directory is inside the document root.
    // A misconfigured absolute path or `..` in assets_dir could otherwise turn
    // this route into an arbitrary file-serving endpoint.
    let canonical_root = tokio::fs::canonicalize(&store.root).await.ok()?;
    let canonical_base = tokio::fs::canonicalize(&assets_dir).await.ok()?;
    if !canonical_base.starts_with(&canonical_root) {
        eprintln!(
            "verso serve: refusing to serve assets outside document root: {}",
            canonical_base.display()
        );
        return Some(StatusCode::BAD_REQUEST.into_response());
    }

    // Verify the requested file path stays within the assets directory.
    // This defeats path traversal variants (URL-encoded, symlink-based, etc.).
    let file_path = canonical_base.join(path);
    let canonical_file = match tokio::fs::canonicalize(&file_path).await {
        Ok(p) => p,
        Err(_) => {
            // File not in doc assets. If it's a SPA embedded file, let serve_spa handle it;
            // otherwise it's a genuine miss and should be a 404.
            let spa_path = format!("assets/{path}");
            if UI_DIST.get_file(&spa_path).is_some() {
                return None;
            }
            return Some(StatusCode::NOT_FOUND.into_response());
        }
    };
    if !canonical_file.starts_with(&canonical_base) {
        return Some(StatusCode::BAD_REQUEST.into_response());
    }
    if run_blocking_store(|| crate::ops::is_verso_file(&store.root, &assets_dir.join(path))) {
        return Some(StatusCode::NOT_FOUND.into_response());
    }

    let bytes = tokio::fs::read(&canonical_file).await.ok()?;
    Some(document_file_response(guess_mime(path), bytes))
}

/// `/d/<local_id>`: a document's page. Browsers get the SPA; other clients
/// get the document itself, as they do at `/`.
async fn serve_doc_page(
    AxumPath(local_id): AxumPath<String>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    State(registry): State<Arc<DocRegistry>>,
) -> Response {
    let Some(doc) = registry.lookup(&local_id).await else {
        return serve_by_path(&local_id, uri, headers, registry).await;
    };
    let base = format!("{}{}", base_url(&headers), doc.page_path());
    match negotiate_doc(&doc, &base, &uri, &headers) {
        Some(resp) => resp,
        None => serve_spa_files(uri).await,
    }
}

/// `/d/<local_id>/<rest>`: where the UI points a document's relative links.
/// `rest` is relative to the document's directory, and names a file in one of
/// its assets directories or another served document.
async fn serve_doc_subpath(
    AxumPath((local_id, rest)): AxumPath<(String, String)>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    State(registry): State<Arc<DocRegistry>>,
) -> Response {
    let Some(doc) = registry.lookup(&local_id).await else {
        return serve_by_path(&format!("{local_id}/{rest}"), uri, headers, registry).await;
    };
    let target = match doc.path.rsplit_once('/') {
        Some((dir, _)) => format!("{dir}/{rest}"),
        None => rest.clone(),
    };
    let no_asset = match revision_asset(&doc.store, &uri, &rest) {
        Some(Ok(asset)) => return asset,
        Some(Err(e)) => Some(e),
        None => match try_serve_linked_file(&doc.store, &rest).await {
            Some(file) => return file,
            None => None,
        },
    };
    // Also if `rest` is a file on disk but `rev` isn't a revision that has it: an
    // assets directory can hold documents, and `rev` may be one of theirs.
    if let Some(target) = registry.find_by_path_refreshing(&target).await {
        return redirect_to_doc(&target, &uri);
    }
    match no_asset {
        Some(e) => AppError(e).into_response(),
        None => not_found_page(uri, &headers).await,
    }
}

/// The `rev` parameters of a query as they are, with a `?` before them, or
/// nothing if there are none.
fn rev_query(uri: &axum::http::Uri) -> String {
    let query = uri.query().unwrap_or_default();
    let revs: Vec<&str> = query
        .split('&')
        // Read each as `named_revision` does, which decodes the name.
        .filter(|pair| query_pairs(pair).iter().any(|(name, _)| name == "rev"))
        .collect();
    if revs.is_empty() {
        return String::new();
    }
    format!("?{}", revs.join("&"))
}

fn query_pairs(query: &str) -> Vec<(String, String)> {
    // Not a URL's own, only something to read the query with.
    let mut url = reqwest::Url::parse("http://localhost").expect("a valid URL");
    url.set_query(Some(query));
    url.query_pairs().into_owned().collect()
}

/// The revision that a document's address names with `?rev=` (protocol §3.5).
fn named_revision(uri: &axum::http::Uri) -> Result<Option<String>> {
    crate::ops::revision_parameter(query_pairs(uri.query().unwrap_or_default()))
        .map_err(|e| BadRequestError(e.to_string()).into())
}

/// Redirect to a document's page, which must show the same revision.
fn redirect_to_doc(doc: &DocRuntime, uri: &axum::http::Uri) -> Response {
    Redirect::temporary(&format!("{}{}", doc.page_path(), rev_query(uri))).into_response()
}

/// `/d/<path>`, where `path` is relative to the served directory rather than
/// starting with a local ID: a document's URL before local IDs (it redirects
/// to the current one), or a file in an assets directory. The UI points a
/// document's `../` links here, resolved against its path.
async fn serve_by_path(
    path: &str,
    uri: axum::http::Uri,
    headers: HeaderMap,
    registry: Arc<DocRegistry>,
) -> Response {
    if let Some(doc) = registry.find_by_path_refreshing(path).await {
        return redirect_to_doc(&doc, &uri);
    }
    let names_revision = !rev_query(&uri).is_empty();
    for doc in registry.list() {
        let rest = match doc.path.rsplit_once('/') {
            Some((dir, _)) => match path.strip_prefix(dir).and_then(|r| r.strip_prefix('/')) {
                Some(rest) => rest,
                None => continue,
            },
            None => path,
        };
        let file = match revision_asset(&doc.store, &uri, rest) {
            Some(asset) => asset.ok(),
            None => try_serve_linked_file(&doc.store, rest).await,
        };
        if let Some(response) = file {
            return response;
        }
    }
    let file = if names_revision {
        // What follows finds files on disk, which no revision here has.
        None
    } else if registry.scope == ServeScope::Daemon {
        try_serve_referenced_file(&registry, path).await
    } else if let Some(root) = &registry.workspace_root {
        serve_file_in_tree(root, &registry.list(), path).await
    } else {
        None
    };
    if let Some(response) = file {
        return response;
    }
    let mut response = not_found_page(uri, &headers).await;
    if names_revision {
        // Also for a browser, which gets a page: it isn't the file (protocol §5.6).
        *response.status_mut() = StatusCode::NOT_FOUND;
    }
    response
}

/// [`serve_file_in_tree`] for the daemon, whose documents share no tree.
/// `path` is relative to the filesystem root, like [`daemon_doc_path`].
///
/// Only a file that a registered document links to is served, under that
/// document's `assets_dirs` alone. The tree is the smallest one holding both
/// the document and the file. It is refused when that is the user's home
/// directory or anything above it: those hold far more than one project.
/// Nothing is served when the home directory isn't known.
async fn try_serve_referenced_file(registry: &DocRegistry, path: &str) -> Option<Response> {
    let home = crate::home::user_home_dir()?;
    let home = tokio::fs::canonicalize(&home).await.unwrap_or(home);
    let target: Vec<&str> = path.split('/').collect();
    let docs = registry.list();
    // Each document with the depth of its directory, and how much of that
    // directory's path the file shares.
    let mut candidates: Vec<(&Arc<DocRuntime>, usize, usize)> = docs
        .iter()
        .map(|doc| {
            let mut dir: Vec<&str> = doc.path.split('/').collect();
            dir.pop();
            let same = |i: usize| {
                dir[i] == target[i] || {
                    let parent = doc.store.root.ancestors().nth(dir.len() - i);
                    parent.is_some_and(|parent| {
                        same_dir_ignoring_case(&parent.join(dir[i]), &parent.join(target[i]))
                    })
                }
            };
            let shared = (0..dir.len().min(target.len()))
                .take_while(|&i| same(i))
                .count();
            (doc, dir.len(), shared)
        })
        .collect();
    // The nearest documents are the likeliest to link to it.
    candidates.sort_by_key(|(_, _, shared)| std::cmp::Reverse(*shared));
    for (doc, depth, shared) in candidates {
        let Some(root) = doc.store.root.ancestors().nth(depth - shared) else {
            continue;
        };
        // Before reading the document: this rules out most misses, and
        // documents in unrelated places.
        let Ok(root) = tokio::fs::canonicalize(root).await else {
            continue;
        };
        let too_broad = root.parent().is_none() || home.starts_with(&root);
        let in_tree = target[shared..].join("/");
        if too_broad || tokio::fs::metadata(root.join(&in_tree)).await.is_err() {
            continue;
        }
        if !run_blocking_store(|| doc.links_to(path)) {
            continue;
        }
        let docs = std::slice::from_ref(doc);
        if let Some(response) = serve_file_in_tree(&root, docs, &in_tree).await {
            return Some(response);
        }
    }
    None
}

/// Whether `a` and `b` are one directory whose name is spelled in different
/// case, on a filesystem that ignores case. A symlink under another name isn't.
fn same_dir_ignoring_case(a: &Path, b: &Path) -> bool {
    let lower = |p: &Path| p.to_string_lossy().to_lowercase();
    lower(a) == lower(b) && matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// The paths that the `../` images and links (Markdown or HTML) in `markdown`
/// lead to, for a document in the directory `dir`, given as path segments.
/// URLs resolve as `rewriteUrl` in `ui/src/lib/markdown.ts` resolves them,
/// since it makes the requests that are checked against these.
fn linked_paths(markdown: &str, dir: &[&str]) -> HashSet<String> {
    use pulldown_cmark::{Event, Options, Parser, Tag};
    use verso_core::html::start_tags;

    // The UI renders footnotes. Without the option, one holding only an image
    // reads as a link definition, and an indented one as a code block.
    let options = verso_core::slug::reader_options() | Options::ENABLE_FOOTNOTES;
    let mut urls = Vec::new();
    // Read as one piece: a tag or comment can span several events.
    let mut html = String::new();
    for event in Parser::new_ext(markdown, options) {
        match event {
            Event::Start(Tag::Image { dest_url, .. } | Tag::Link { dest_url, .. }) => {
                urls.push(dest_url.into_string());
            }
            Event::Html(piece) | Event::InlineHtml(piece) => html.push_str(&piece),
            _ => {}
        }
    }
    for tag in start_tags(&html) {
        urls.extend(
            ["src", "href"]
                .iter()
                .filter_map(|name| tag.attribute(name)),
        );
    }
    urls.iter()
        .filter_map(|url| resolve_url(url, dir))
        .collect()
}

/// The path that `url` leads to from the directory `dir`. `None` unless it is
/// a relative URL with a `..` in it.
fn resolve_url(url: &str, dir: &[&str]) -> Option<String> {
    let path = url.split(['?', '#']).next()?;
    let has_scheme = path.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    });
    let path = percent_encoding::percent_decode_str(path).decode_utf8_lossy();
    if has_scheme || path.starts_with('/') || !path.split('/').any(|s| s == "..") {
        return None;
    }
    let mut resolved = dir.to_vec();
    for segment in path.split('/') {
        match segment {
            ".." => drop(resolved.pop()),
            "." => {}
            _ => resolved.push(segment),
        }
    }
    Some(resolved.join("/"))
}

/// Find `path`, relative to `root`, in an assets directory that has no
/// document next to it (`designs/spec.md` linking `../assets/x.png`). `docs`
/// are the documents under `root` whose configuration counts.
///
/// Such a directory has no configuration of its own, so it goes by the
/// `assets_dirs` of `docs`. A name listed there counts only in the directories
/// above the document listing it: `data` in one document's config must not
/// open every `data/` in the workspace. The conventional name `assets` counts
/// anywhere (`../shared/assets/x.png`). Everything else is as if a document
/// sat next to the directory: see [`serve_file_within`]. One
/// document's `assets_dirs` never opens up a directory where others live:
/// with a document next to the assets directory, or anywhere between it and
/// the file, only that document's own configuration counts.
async fn serve_file_in_tree(root: &Path, docs: &[Arc<DocRuntime>], path: &str) -> Option<Response> {
    let segments: Vec<&str> = path.split('/').collect();
    if segments.iter().any(|s| s.is_empty() || s.starts_with('.')) {
        return None;
    }
    let root = tokio::fs::canonicalize(root).await.ok()?;
    // Most misses end here, before any document is looked at.
    let file = root.join(path);
    let real_file = tokio::fs::canonicalize(&file).await.ok()?;
    if !tokio::fs::metadata(&real_file).await.ok()?.is_file() {
        return None;
    }

    // The deepest directory above the file with a document in it. Looked up on
    // disk, from the file's real path: that costs the same however many
    // documents are served, and a directory's spelling (symlinks, or `Guides`
    // for `guides` where the filesystem ignores case) doesn't matter.
    let doc_dir = run_blocking_store(|| {
        let dirs = real_file.ancestors().skip(1);
        dirs.take_while(|dir| dir.starts_with(&root))
            .find(|dir| has_store(dir))
            .map(Path::to_path_buf)
    });

    // Checked after symlinks: a link can lead out of the workspace, or into a
    // directory it leaves out.
    let in_workspace = |real_dir: &Path| {
        real_dir.strip_prefix(&root).is_ok_and(|rel| {
            rel.components()
                .all(|c| !is_skipped_dir(&c.as_os_str().to_string_lossy()))
        })
    };

    // The directories an assets directory may be in, with their real paths.
    let mut parents: Vec<(PathBuf, PathBuf, &[&str])> = Vec::new();
    for depth in 0..segments.len() {
        let (parent, rest) = segments.split_at(depth);
        let parent = root.join(parent.join("/"));
        let real_parent = tokio::fs::canonicalize(&parent).await.ok()?;
        if !in_workspace(&real_parent) {
            break;
        }
        if !doc_dir
            .as_ref()
            .is_some_and(|d| d.starts_with(&real_parent))
        {
            parents.push((parent, real_parent, rest));
        }
    }
    if parents.is_empty() {
        return None;
    }

    // For each name listed in a config, the `parents` it leads to the file from.
    let mut matches: HashMap<String, Vec<usize>> = HashMap::new();
    for doc in docs {
        for dir in configured_assets_dirs(&doc.store).unwrap_or_default() {
            // `""`, a document's own directory, names no directory to find.
            let name: Vec<&str> = dir
                .split('/')
                .filter(|s| !s.is_empty() && *s != ".")
                .collect();
            if name.is_empty() {
                continue;
            }
            let anywhere = name == ["assets"];
            let depth = name.len();
            let name = name.join("/");
            if !matches.contains_key(&name) {
                let mut found = Vec::new();
                for (i, (parent, _, rest)) in parents.iter().enumerate() {
                    if rest.len() <= depth {
                        continue;
                    }
                    // Compared as the filesystem does, which may ignore case.
                    let base = tokio::fs::canonicalize(parent.join(&name)).await;
                    let requested = tokio::fs::canonicalize(parent.join(rest[..depth].join("/")));
                    let Ok(base) = base else { continue };
                    if in_workspace(&base) && requested.await.is_ok_and(|r| r == base) {
                        found.push(i);
                    }
                }
                matches.insert(name.clone(), found);
            }
            for &i in &matches[&name] {
                let (parent, real_parent, _) = &parents[i];
                if !anywhere {
                    let doc_dir = tokio::fs::canonicalize(&doc.store.root).await;
                    if !doc_dir.is_ok_and(|d| d.starts_with(real_parent)) {
                        continue;
                    }
                }
                if let Some(response) = serve_file_within(parent, &parent.join(&name), &file).await
                {
                    return Some(response);
                }
            }
        }
    }
    None
}

/// Whether `dir` directly holds a document's `.verso.<stem>/` store.
fn has_store(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            let name = e.file_name();
            let stem = name.to_str().and_then(|n| n.strip_prefix(".verso."));
            stem.is_some_and(|s| !s.is_empty()) && e.path().is_dir()
        })
    })
}

/// The document's current `assets_dirs`, relative to its directory. `None` if
/// its config is missing or invalid.
///
/// Read without the store's lock, so that a file request never waits for a
/// long write to some document. `Store::write_config` replaces the file
/// atomically, so this sees either the old config or the new one.
fn configured_assets_dirs(store: &Store) -> Option<Vec<String>> {
    let config = std::fs::read_to_string(store.verso_dir().join("config.toml")).ok()?;
    let config: verso_core::store::Config = toml::from_str(&config).ok()?;
    config.document.resolve_assets_dirs().ok()
}

/// Not a document, not a file: a browser gets the SPA's "not found" page; an
/// image or script request gets a real 404, not HTML.
async fn not_found_page(uri: axum::http::Uri, headers: &HeaderMap) -> Response {
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !accept_has(accept, "text/html") {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_spa_files(uri).await
}

/// Find `rest`, relative to the document's directory, in its assets
/// directories, or as a file that HEAD records.
///
/// Unlike `/assets/` (`try_serve_doc_asset`), which maps the URL onto the
/// first assets directory only, this checks every configured directory: the
/// URL here keeps the directory name (`images/x.png`), so each entry in
/// `assets_dirs` is reachable under its own name, the way a relative link in
/// the document resolves on disk.
async fn try_serve_linked_file(store: &Store, rest: &str) -> Option<Response> {
    // A path can be recorded with empty segments, such as `assets//x.png`, which
    // mean nothing on disk. Without them, none is taken for an absolute path.
    fn segments(path: &str) -> impl Iterator<Item = &str> {
        path.split('/').filter(|segment| !segment.is_empty())
    }
    // Never serve dot-paths (`.verso.<stem>/` stores) or climb out with `..`,
    // even when an assets directory is the document's own directory.
    if segments(rest).any(|segment| segment.starts_with('.')) || names_another_place(rest) {
        return None;
    }
    let path = segments(rest).collect::<Vec<_>>().join("/");
    for assets_dir in configured_assets_dirs(store)? {
        let assets_dir = store.root.join(assets_dir);
        let response = serve_file_within(&store.root, &assets_dir, &store.root.join(&path)).await;
        if response.is_some() {
            return response;
        }
    }

    // What HEAD records stays an asset if `assets_dirs` doesn't have its directory
    // (spec §23.3). That is for these very files, and not for others beside them,
    // and only with the contents that HEAD records: it can come from someone else,
    // and name any file of the user.
    let recorded_file = || {
        let head = store.read_revision(&store.read_head().ok()??).ok()?;
        let mut recorded = head.assets.iter();
        let is_requested = |recorded: &str| {
            let recorded = segments(recorded).filter(|segment| *segment != ".");
            recorded.eq(segments(rest))
        };
        let asset = recorded.find(|asset| is_requested(&asset.path))?;
        let is_recorded = |bytes: &Vec<u8>| objects::compute_asset_hash(bytes).0 == asset.hash;
        let file = crate::ops::resolve_asset_file(store, &path)?;
        let on_disk = std::fs::read(file).ok().filter(is_recorded);
        on_disk.or_else(|| {
            let blob = store.read_asset_blob(&asset.hash).ok();
            blob.filter(is_recorded)
        })
    };
    let bytes = run_blocking_store(recorded_file)?;
    Some(document_file_response(guess_mime(&path), bytes))
}

/// Serve `file` if it exists and resolves (after symlinks) inside `base`,
/// which itself must be strictly inside `root`. `None` otherwise.
///
/// An assets directory that is the document's own directory (`""`) is
/// refused: through `/d/` it would expose every file under it, including
/// other documents and anything else in the workspace tree.
///
/// An assets directory that merely *contains* documents (say
/// `assets_dirs = ["docs"]` over a folder of `.md` files) is not refused:
/// their working copies are served like any other file in it. That is the
/// author's configuration choice; the stores themselves stay unreachable
/// because `try_serve_linked_file` refuses dot-path segments.
async fn serve_file_within(root: &Path, base: &Path, file: &Path) -> Option<Response> {
    let canonical_root = tokio::fs::canonicalize(root).await.ok()?;
    let canonical_base = tokio::fs::canonicalize(base).await.ok()?;
    if canonical_base == canonical_root || !canonical_base.starts_with(&canonical_root) {
        return None;
    }
    let canonical_file = tokio::fs::canonicalize(file).await.ok()?;
    if !canonical_file.starts_with(&canonical_base)
        || !tokio::fs::metadata(&canonical_file).await.ok()?.is_file()
    {
        return None;
    }
    // The requested spelling was checked for dot-segments, but a symlink
    // inside the assets dir (`assets/pub -> ../.verso.doc`) can still land in
    // a store. Check where the file really is.
    let hidden = canonical_file
        .strip_prefix(&canonical_root)
        .ok()?
        .components()
        .any(|c| c.as_os_str().to_string_lossy().starts_with('.'));
    if hidden || run_blocking_store(|| crate::ops::is_verso_file(root, file)) {
        return None;
    }
    let bytes = tokio::fs::read(&canonical_file).await.ok()?;
    Some(document_file_response(
        guess_mime(&canonical_file.to_string_lossy()),
        bytes,
    ))
}

async fn serve_spa(
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
    State(registry): State<Arc<DocRegistry>>,
) -> Response {
    if registry.scope == ServeScope::Daemon {
        return match uri.path() {
            "/" => daemon_root(registry, &uri).await,
            _ => serve_spa_files(uri).await,
        };
    }

    if uri.path() == "/" && registry.has_list_at_root() {
        return Redirect::to("/home").into_response();
    }

    // The UI's own files, such as the icon, aren't the document, whatever
    // `Accept` says. `index.html` is the document's page, so it negotiates.
    // Not `get_file`, which also finds `index.html` as `index.html/`.
    let name = uri.path().trim_start_matches('/');
    if name != "index.html" && UI_DIST.files().any(|f| f.path().as_os_str() == name) {
        return serve_spa_files(uri).await;
    }

    // Content negotiation for the default document: single-document mode, or
    // a served directory of documents at `/`. A `--workspace` tree has no one
    // document to stand for, and its documents negotiate under /d/.
    if let Some(doc) = registry
        .default_doc()
        .filter(|_| registry.scope != ServeScope::Workspace)
    {
        let base = base_url(&headers);
        // `/index.md` pins the response to Markdown + hint, regardless of
        // Accept — for LLM browsing tools that can't set request headers.
        if uri.path() == "/index.md" {
            return markdown_response(&doc.store, &base, &uri, false);
        }
        if let Some(resp) = negotiate_doc(doc, &base, &uri, &headers) {
            return resp;
        }
    }

    serve_spa_files(uri).await
}

/// `/` on the daemon: the document list, or the document when the index has
/// only that one. An archived or missing document still needs the list, where
/// it can be brought back. With none, say what to do instead.
async fn daemon_root(registry: Arc<DocRegistry>, uri: &axum::http::Uri) -> Response {
    let (entries, only) = spawn_blocking(move || {
        registry.refresh_or_warn();
        let entries = registry.indexed();
        let only = match entries.as_slice() {
            // As the list sees it: a file without its store is missing too.
            [entry] if !entry.archived && index::is_on_disk(Path::new(&entry.path)) => {
                registry.get(&entry.local_id)
            }
            _ => None,
        };
        (entries, only)
    })
    .await;
    match only {
        _ if entries.is_empty() => {
            "No verso documents yet. Open one with `verso open <file.md>`.\n".into_response()
        }
        Some(doc) => redirect_to_doc(&doc, uri),
        None => Redirect::to("/home").into_response(),
    }
}

/// The document itself, for a client that isn't a browser: JSON or Markdown,
/// by `Accept`. `None` when the client wants HTML. `base` is the document's
/// URL, which the Markdown hint builds API URLs from. If `uri` names a revision,
/// it is that one or an error, never the latest text.
fn negotiate_doc(
    doc: &DocRuntime,
    base: &str,
    uri: &axum::http::Uri,
    headers: &HeaderMap,
) -> Option<Response> {
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if accept_has(accept, "application/json") {
        return Some(with_vary(
            json_response(doc, uri).unwrap_or_else(|e| AppError(e).into_response()),
        ));
    }
    if accept_has(accept, "text/html") {
        return None;
    }
    // text/markdown → clean Markdown; anything else (*/* or absent) → Markdown + hint
    let clean = accept_has(accept, "text/markdown");
    Some(markdown_response(&doc.store, base, uri, clean))
}

/// The response header with the ID of the revision that the address names. Clean
/// Markdown has no other place for it.
pub(crate) const REVISION_HEADER: header::HeaderName =
    header::HeaderName::from_static("x-verso-revision");

fn json_response(doc: &DocRuntime, uri: &axum::http::Uri) -> Result<Response> {
    let Some(rev) = named_revision(uri)? else {
        return Ok(Json(build_doc_response(doc)?).into_response());
    };
    let revision = build_revision_detail_response(&doc.store, &rev)?;
    let rev_id = revision.revision.rev_id.clone();
    let response = NamedRevisionResponse {
        local_id: doc.local_id.clone(),
        path: doc.path.clone(),
        title: document_api::title(&doc.store, &revision.content),
        filename: document_api::filename(&doc.store),
        revision,
    };
    Ok(([(REVISION_HEADER, rev_id)], Json(response)).into_response())
}

fn markdown_response(store: &Store, base: &str, uri: &axum::http::Uri, clean: bool) -> Response {
    let build = || -> Result<Response> {
        let content_type = [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")];
        let Some(rev) = named_revision(uri)? else {
            let body = build_markdown_response(store, base, clean)?;
            return Ok((content_type, body).into_response());
        };
        let RevisionDetailResponse { revision, content } =
            build_revision_detail_response(store, &rev)?;
        let body = if clean {
            content
        } else {
            // Who asks for `/index.md` may be unable to set `Accept`, and could
            // get the web page at `base`.
            let latest = match uri.path() {
                "/index.md" => format!("{base}/index.md"),
                _ => base.to_string(),
            };
            let comment = build_revision_hint_comment(base, &latest, &revision.rev_id);
            format!("{comment}\n\n{content}")
        };
        let rev_id = [(REVISION_HEADER, revision.rev_id)];
        Ok((content_type, rev_id, body).into_response())
    };
    with_vary(build().unwrap_or_else(|e| AppError(e).into_response()))
}

/// Adds `Vary: Accept` to any response (used for error paths in the negotiated route).
fn with_vary(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert(header::VARY, axum::http::HeaderValue::from_static("Accept"));
    resp
}

fn build_markdown_response(store: &Store, base: &str, clean: bool) -> Result<String> {
    run_blocking_store(|| {
        let _guard = store.read_lock()?;
        let content = store.read_working_copy()?;
        if clean {
            return Ok(content);
        }
        let head = store.read_head()?;
        let comment = build_api_hint_comment(base, head.as_deref());
        Ok(format!("{}\n\n{}", comment, content))
    })
}

async fn serve_spa_files(uri: axum::http::Uri) -> Response {
    let path = uri.path().trim_start_matches('/');

    // Try exact file match
    if let Some(file) = UI_DIST.get_file(path) {
        return Response::builder()
            .header(header::CONTENT_TYPE, guess_mime(path))
            .header(header::VARY, "Accept")
            .body(axum::body::Body::from(file.contents().to_vec()))
            .unwrap();
    }

    // SPA fallback: serve index.html with Vary header (same URL returns different types)
    if let Some(index) = UI_DIST.get_file("index.html") {
        return Response::builder()
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::VARY, "Accept")
            .body(axum::body::Body::from(index.contents().to_vec()))
            .unwrap();
    }

    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_TYPE, "text/plain")
        .header(header::VARY, "Accept")
        .body(axum::body::Body::from("UI not built. Run: just ui-build\n"))
        .unwrap()
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Read a revision by its full ID or a unique prefix of one (at least 4 lowercase
/// hex characters). The ID comes from the URL, so it is validated before it
/// touches the filesystem.
fn resolve_revision(store: &Store, prefix: &str) -> Result<Revision> {
    let is_hex = prefix
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !(4..=64).contains(&prefix.len()) || !is_hex {
        return Err(RevisionLookupError::Invalid(prefix.to_string()).into());
    }

    // One that can't be read isn't found, and doesn't make another one ambiguous.
    let matches = document_api::find_revisions(store, prefix)?;
    let matches: Vec<Revision> = matches.into_iter().flatten().collect();
    match matches.len() {
        0 => Err(RevisionLookupError::NotFound(prefix.to_string()).into()),
        1 => Ok(matches.into_iter().next().unwrap()),
        n => Err(RevisionLookupError::Ambiguous(prefix.to_string(), n).into()),
    }
}

// ---------------------------------------------------------------------------
// Error handling
// ---------------------------------------------------------------------------

struct AppError(anyhow::Error);

/// A client-caused error that maps to `409 Conflict` instead of the default 500.
#[derive(Debug)]
struct ConflictError(String);

impl std::fmt::Display for ConflictError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConflictError {}

/// A malformed request; maps to `400 Bad Request`.
#[derive(Debug)]
struct BadRequestError(String);

impl std::fmt::Display for BadRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BadRequestError {}

/// A request that its sender isn't allowed to make; maps to `403 Forbidden`.
#[derive(Debug)]
struct ForbiddenError(String);

impl std::fmt::Display for ForbiddenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ForbiddenError {}

/// A client-named object that doesn't exist; maps to `404 Not Found`.
#[derive(Debug)]
struct NotFoundError(String);

impl std::fmt::Display for NotFoundError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotFoundError {}

/// A revision ID from the URL that is malformed (400), matches nothing (404),
/// or is an ambiguous prefix (400).
#[derive(Debug)]
enum RevisionLookupError {
    Invalid(String),
    NotFound(String),
    Ambiguous(String, usize),
}

impl std::fmt::Display for RevisionLookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(id) => write!(f, "invalid revision id: {}", id),
            Self::NotFound(id) => write!(f, "revision not found: {}", id),
            Self::Ambiguous(id, n) => {
                write!(f, "ambiguous revision prefix: {} ({} matches)", id, n)
            }
        }
    }
}

impl std::error::Error for RevisionLookupError {}

impl AppError {
    /// Like `into_response`, with `store`'s directories left out of the
    /// message: the document is named by file name only.
    fn into_response_for(self, store: &Store) -> Response {
        // Has more than a message, and names no directory.
        if self.0.is::<AuthorChangedError>() {
            return self.into_response();
        }
        let mut message = self.0.to_string();
        let wc = store.working_copy_path();
        if let Some(name) = wc.file_name() {
            message = message.replace(&wc.display().to_string(), &name.to_string_lossy());
        }
        let dirs = [
            Some(store.verso_dir()),
            wc.parent().map(Path::to_path_buf),
            Some(store.root.clone()),
        ];
        for dir in dirs.into_iter().flatten() {
            let dir = dir.display().to_string();
            if !dir.is_empty() {
                message = message.replace(&format!("{dir}/"), "").replace(&dir, "");
            }
        }
        let mut resp = self.into_response();
        *resp.body_mut() =
            axum::body::Body::from(serde_json::json!({ "error": message }).to_string());
        resp
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        if crate::ops::is_working_copy_changed(&self.0) {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": "the file kept changing on disk, please retry",
                })),
            )
                .into_response();
        }
        if let Some(AuthorChangedError(author)) = self.0.downcast_ref() {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": self.0.to_string(),
                    "code": "AUTHOR_CHANGED",
                    "author": author,
                })),
            )
                .into_response();
        }
        let status = if self.0.downcast_ref::<ConflictError>().is_some()
            || self
                .0
                .downcast_ref::<crate::cli::MissingDocIdError>()
                .is_some()
            || crate::ops::is_dirty_working_copy(&self.0)
        {
            StatusCode::CONFLICT
        } else if self.0.is::<crate::cli::DocumentDeleted>() {
            StatusCode::GONE
        } else if self.0.downcast_ref::<ForbiddenError>().is_some() {
            StatusCode::FORBIDDEN
        } else if self.0.downcast_ref::<NotFoundError>().is_some() {
            StatusCode::NOT_FOUND
        } else if self.0.downcast_ref::<BadRequestError>().is_some() {
            StatusCode::BAD_REQUEST
        } else if let Some(e) = self.0.downcast_ref::<RevisionLookupError>() {
            match e {
                RevisionLookupError::NotFound(_) => StatusCode::NOT_FOUND,
                RevisionLookupError::Invalid(_) | RevisionLookupError::Ambiguous(..) => {
                    StatusCode::BAD_REQUEST
                }
            }
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        (
            status,
            Json(serde_json::json!({"error": self.0.to_string()})),
        )
            .into_response()
    }
}

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(err: E) -> Self {
        AppError(err.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicU32;

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn tmp_dir() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("verso-serve-test-{}-{}", std::process::id(), n));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn init_doc(dir: &Path) {
        Store::init(dir, "document").unwrap();
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store.overwrite_working_copy("# Test Doc\n").unwrap();
    }

    /// Initialize a verso document with an initial revision committed to HEAD.
    /// Returns the initial revision ID.
    fn init_doc_with_revision(dir: &Path, content: &str, contributor: &str) -> String {
        Store::init(dir, "document").unwrap();
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let canonical = canon::canonicalize(content);
        let content_hash = canon::content_hash(&canonical);
        let rev_id = Revision::compute_id(&[], contributor, Some("initial"), &content_hash, &[]);
        let rev = Revision {
            rev_id: rev_id.clone(),
            parents: vec![],
            contributor: contributor.to_string(),
            message: Some("initial".to_string()),
            content_hash,
            assets: vec![],
            created_at: "2025-01-01T00:00:00.000Z".to_string(),
            session: None,
        };
        store
            .store_object(&rev.content_hash, canonical.as_bytes())
            .unwrap();
        store.store_revision(&rev).unwrap();
        store.write_head(&rev_id).unwrap();
        store.overwrite_working_copy(&canonical).unwrap();
        rev_id
    }

    #[test]
    fn test_discover_single_doc() {
        let root = tmp_dir();
        let doc = root.join("my-doc");
        fs::create_dir_all(&doc).unwrap();
        init_doc(&doc);

        let docs = discover_workspace(&root).unwrap();
        assert_eq!(docs.len(), 1);
        // Key is "<dir>/<stem>" for documents in subdirectories
        assert!(docs.contains_key("my-doc/document"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_discover_multiple_docs() {
        let root = tmp_dir();
        let doc_a = root.join("doc-a");
        let doc_b = root.join("doc-b");
        fs::create_dir_all(&doc_a).unwrap();
        fs::create_dir_all(&doc_b).unwrap();
        init_doc(&doc_a);
        init_doc(&doc_b);

        let docs = discover_workspace(&root).unwrap();
        assert_eq!(docs.len(), 2);
        assert!(docs.contains_key("doc-a/document"));
        assert!(docs.contains_key("doc-b/document"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_discover_nested_docs() {
        let root = tmp_dir();
        let nested = root.join("designs").join("auth-spec");
        fs::create_dir_all(&nested).unwrap();
        init_doc(&nested);

        let docs = discover_workspace(&root).unwrap();
        assert_eq!(docs.len(), 1);
        assert!(docs.contains_key("designs/auth-spec/document"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_discover_root_doc() {
        let root = tmp_dir();
        init_doc(&root);

        let docs = discover_workspace(&root).unwrap();
        assert_eq!(docs.len(), 1);
        // Root-level documents use just the stem as key
        assert!(docs.contains_key("document"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_discover_empty_dir() {
        let root = tmp_dir();
        let docs = discover_workspace(&root).unwrap();
        assert!(docs.is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_discover_skips_hidden_dirs() {
        let root = tmp_dir();
        let hidden = root.join(".hidden-dir");
        fs::create_dir_all(&hidden).unwrap();
        init_doc(&hidden);

        let docs = discover_workspace(&root).unwrap();
        assert!(docs.is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_watch_while_open_runs_until_the_last_handle_drops() {
        let root = tempfile::tempdir().unwrap();
        init_doc(root.path());
        let store = Arc::new(find_store_in_dir(root.path()).unwrap());
        let mut doc = DocRuntime::new("id".into(), "document".into(), store.clone());
        doc.watch = Some(Mutex::new(Weak::new()));
        let doc = Arc::new(doc);
        let mut rx = doc.tx.subscribe();

        let first = doc.watch_while_open().unwrap();
        let second = doc.watch_while_open().unwrap();
        assert!(Arc::ptr_eq(&first, &second), "tabs share one watch");
        drop(first);

        // Rewritten until seen: the OS may take a moment to start reporting.
        let seen = async {
            loop {
                fs::write(store.working_copy_path(), "# Changed on disk\n").unwrap();
                let next = tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv());
                if let Ok(Ok(msg)) = next.await {
                    if msg.contains("Changed on disk") {
                        break;
                    }
                }
            }
        };
        tokio::time::timeout(ARRIVES, seen)
            .await
            .expect("the change reaches the document's clients");

        drop(second);
        let slot = doc.watch.as_ref().unwrap().lock().unwrap();
        assert!(slot.upgrade().is_none(), "the watch has stopped");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_following_a_document_that_cannot_be_watched_fails() {
        let root = tempfile::tempdir().unwrap();
        init_doc(root.path());
        let registry = DocRegistry::daemon();
        let file = root.path().join("document.md");
        let store = Store::open_for_file(&file).unwrap();
        let verso_dir = store.verso_dir();
        registry.add_indexed("abcdefghijkl", &file.to_string_lossy(), store);
        assert!(registry.follow("abcdefghijkl").is_ok());

        fs::remove_dir_all(verso_dir).unwrap();
        let error = registry.follow("abcdefghijkl").err().unwrap();
        assert!(error.to_string().contains("can't be watched"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_a_replaced_store_is_still_followed() {
        use std::time::Duration;

        let root = tempfile::tempdir().unwrap();
        init_doc(root.path());
        let registry = DocRegistry::daemon();
        let file = root.path().join("document.md");
        let store = Store::open_for_file(&file).unwrap();
        let dir = store.verso_dir();
        registry.add_indexed("abcdefghijkl", &file.to_string_lossy(), store);
        let mut messages = registry.follow("abcdefghijkl").unwrap();
        // Without a message for this long, no more are expected.
        const QUIET: Duration = Duration::from_secs(3);
        async fn next_review(messages: &mut DocMessages, limit: Duration) -> bool {
            let review = async {
                loop {
                    if let DocMessage::Json(json) = messages.next().await {
                        if json["type"] == "review" {
                            break;
                        }
                    }
                }
            };
            tokio::time::timeout(limit, review).await.is_ok()
        }

        // As `unpack --force` does.
        let old = root.path().join(".verso-tmp-unpack");
        fs::rename(&dir, &old).unwrap();
        fs::remove_dir_all(&old).unwrap();
        Store::init(root.path(), "document").unwrap();
        assert!(
            next_review(&mut messages, ARRIVES).await,
            "the new store is noticed"
        );
        while next_review(&mut messages, QUIET).await {}
        fs::write(dir.join("comments.jsonl"), "{}\n").unwrap();
        assert!(next_review(&mut messages, ARRIVES).await, "and watched");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_a_locked_store_does_not_block_its_watch() {
        let root = tempfile::tempdir().unwrap();
        init_doc(root.path());
        let store = find_store_in_dir(root.path()).unwrap();
        let lock = fs::File::create(store.lock_path()).unwrap();
        lock.lock().unwrap();
        let started = std::time::Instant::now();
        let reading = tokio::spawn(async move { read_snapshot(&store).await });
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        assert!(!reading.is_finished(), "waits for the lock");
        reading.abort();
        assert!(reading.await.unwrap_err().is_cancelled());
        assert!(started.elapsed() < crate::catalog::FULL_LOCK_WAIT);

        let store = find_store_in_dir(root.path()).unwrap();
        drop(lock);
        assert_eq!(read_snapshot(&store).await.unwrap().0, "# Test Doc\n");
    }

    #[test]
    fn test_registry_gives_each_document_a_stable_id() {
        let root = tmp_dir();
        for dir in ["a", "b"] {
            fs::create_dir_all(root.join(dir)).unwrap();
            init_doc(&root.join(dir));
        }
        let open = || DocRegistry::new(discover_workspace(&root).unwrap(), ServeScope::Workspace);

        let registry = open();
        let docs = registry.list();
        let paths: Vec<&str> = docs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(paths, ["a/document", "b/document"]);
        assert!(registry.is_default(&docs[0]));
        assert!(!registry.is_default(&docs[1]));
        assert_ne!(docs[0].local_id, docs[1].local_id);
        for doc in &docs {
            assert_eq!(doc.local_id.len(), 12);
            assert!(doc.local_id.bytes().all(|b| b.is_ascii_alphanumeric()));
            assert!(Arc::ptr_eq(&registry.get(&doc.local_id).unwrap(), doc));
        }
        assert!(registry.get("nonexistent").is_none());
        // A path is not an ID.
        assert!(registry.get("a/document").is_none());

        // Restarting the server keeps the IDs, so open tabs still work.
        let ids = |r: &DocRegistry| -> Vec<String> {
            r.list().iter().map(|d| d.local_id.clone()).collect()
        };
        assert_eq!(ids(&open()), ids(&registry));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_open_store_at_path_file() {
        let root = tmp_dir();
        init_doc(&root);

        // Passing the .md file directly should dispatch to open_for_file
        let file = root.join("document.md");
        let store = open_store_at_path(&file).unwrap();
        assert_eq!(store.stem, "document");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_open_store_at_path_dir() {
        let root = tmp_dir();
        init_doc(&root);

        // Passing the directory should dispatch to find_store_in_dir
        let store = open_store_at_path(&root).unwrap();
        assert_eq!(store.stem, "document");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_open_store_at_path_nonexistent_md() {
        let root = tmp_dir();
        init_doc(&root);

        // A .md path that doesn't exist should dispatch to open_for_file and
        // produce an error from open_for_file (not a "no verso document found" dir error)
        let nonexistent = root.join("missing.md");
        let err = open_store_at_path(&nonexistent).unwrap_err();
        let msg = err.to_string();
        // Should mention the file, not give a generic directory-not-found message
        assert!(
            msg.contains("missing.md") || msg.contains(".verso.missing"),
            "unexpected error: {}",
            msg
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_guess_mime() {
        assert_eq!(guess_mime("file.svg"), "image/svg+xml");
        assert_eq!(guess_mime("file.png"), "image/png");
        assert_eq!(guess_mime("file.jpg"), "image/jpeg");
        assert_eq!(guess_mime("file.jpeg"), "image/jpeg");
        assert_eq!(guess_mime("file.gif"), "image/gif");
        assert_eq!(guess_mime("file.webp"), "image/webp");
        assert_eq!(guess_mime("file.pdf"), "application/pdf");
        assert_eq!(guess_mime("file.js"), "application/javascript");
        assert_eq!(guess_mime("file.css"), "text/css");
        assert_eq!(guess_mime("file.unknown"), "application/octet-stream");
    }

    #[tokio::test]
    async fn test_serve_asset_content_type() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        // Create assets dir with a test SVG
        let assets_dir = root.join("assets");
        fs::create_dir_all(&assets_dir).unwrap();
        fs::write(assets_dir.join("logo.svg"), b"<svg></svg>").unwrap();

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        // Existing asset → 200 with correct Content-Type
        let resp = router
            .clone()
            .oneshot(
                Request::get("/assets/logo.svg")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("content-type")
                .unwrap()
                .to_str()
                .unwrap(),
            "image/svg+xml"
        );
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], b"<svg></svg>");

        // Missing asset → 404
        let resp = router
            .clone()
            .oneshot(
                Request::get("/assets/missing.png")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // Path traversal attempt → 400 or 404 (never the file)
        let resp = router
            .oneshot(
                Request::get("/assets/../document.md")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            resp.status() == StatusCode::BAD_REQUEST || resp.status() == StatusCode::NOT_FOUND,
            "expected 400 or 404, got {}",
            resp.status()
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_accept_has() {
        // Exact matches
        assert!(accept_has("application/json", "application/json"));
        assert!(accept_has("text/html", "text/html"));
        assert!(accept_has("text/markdown", "text/markdown"));

        // Case-insensitive
        assert!(accept_has("Application/JSON", "application/json"));
        assert!(accept_has("TEXT/HTML", "text/html"));

        // Quality parameters stripped
        assert!(accept_has("application/json;q=0.9", "application/json"));
        assert!(accept_has(
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            "text/html"
        ));

        // Multi-type Accept
        assert!(accept_has(
            "application/json, text/html",
            "application/json"
        ));
        assert!(accept_has("application/json, text/html", "text/html"));
        assert!(accept_has("application/json,text/html", "application/json"));

        // No false positives
        assert!(!accept_has("application/jsonp", "application/json"));
        assert!(!accept_has("text/html-extra", "text/html"));
        assert!(!accept_has("text/markdown-extra", "text/markdown"));

        // */* does not match specific types
        assert!(!accept_has("*/*", "application/json"));
        assert!(!accept_has("*/*", "text/html"));

        // Absent / empty
        assert!(!accept_has("", "application/json"));
    }

    #[test]
    fn test_build_api_hint_comment_with_head() {
        let comment = build_api_hint_comment("http://localhost:3773", Some("abc123"));
        assert!(comment.starts_with("<!-- This is a verso document. verso-api-version: 1"));
        assert!(comment.contains("abc123"));
        assert!(comment.contains("http://localhost:3773/api/revisions/abc123"));
        assert!(comment.contains("include parent: abc123 in body"));
        assert!(comment.contains("POST http://localhost:3773/api/revisions\n"));
        assert!(comment.contains("POST http://localhost:3773/api/comments"));
        assert!(comment.contains("POST http://localhost:3773/api/suggestions"));
        assert!(comment.contains("If you don't know verso, fetch: https://vso.pub/agents/v1.md"));
        assert!(comment.ends_with("-->"));
    }

    #[test]
    fn test_build_api_hint_comment_no_head() {
        let comment = build_api_hint_comment("http://localhost:3773", None);
        assert!(comment.starts_with("<!-- This is a verso document. verso-api-version: 1"));
        assert!(comment.contains("Push the first revision"));
        assert!(!comment.contains("include parent:"));
        assert!(comment.contains("If you don't know verso, fetch: https://vso.pub/agents/v1.md"));
        assert!(comment.ends_with("-->"));
    }

    #[tokio::test]
    async fn test_content_negotiation_json() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::get("/")
                    .header("Accept", "application/json")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(ct.contains("application/json"), "got: {}", ct);
        assert_eq!(
            resp.headers().get("vary").unwrap().to_str().unwrap(),
            "Accept"
        );

        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json.get("content").is_some());

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_content_negotiation_markdown_clean() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::get("/")
                    .header("Accept", "text/markdown")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(ct.contains("text/markdown"), "got: {}", ct);
        assert_eq!(
            resp.headers().get("vary").unwrap().to_str().unwrap(),
            "Accept"
        );

        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let text = std::str::from_utf8(&body).unwrap();
        // Clean markdown: no HTML comment
        assert!(
            !text.contains("<!--"),
            "expected no comment, got:\n{}",
            text
        );
        assert!(text.contains("# Test Doc"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_content_negotiation_markdown_with_hint() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        // Accept: */* (curl default)
        let resp = router
            .clone()
            .oneshot(
                Request::get("/")
                    .header("Accept", "*/*")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(ct.contains("text/markdown"), "got: {}", ct);
        assert_eq!(
            resp.headers().get("vary").unwrap().to_str().unwrap(),
            "Accept"
        );

        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let text = std::str::from_utf8(&body).unwrap();
        // Should have API hint comment at the start, followed by a blank line
        assert!(
            text.starts_with("<!-- This is a verso document. verso-api-version: 1"),
            "expected comment at start, got:\n{}",
            &text[..200.min(text.len())]
        );
        assert!(
            text.contains("-->\n\n"),
            "expected blank line after closing -->, got:\n{}",
            &text[..200.min(text.len())]
        );
        assert!(text.contains("# Test Doc"));

        // No Accept header (absent)
        let resp = router
            .oneshot(Request::get("/").body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(ct.contains("text/markdown"), "got: {}", ct);

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_index_md_no_accept_returns_markdown() {
        // /index.md pins the response to Markdown + hint regardless of Accept.
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        // No Accept header
        let resp = router
            .clone()
            .oneshot(
                Request::get("/index.md")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(ct.contains("text/markdown"), "got: {}", ct);
        assert_eq!(
            resp.headers().get("vary").unwrap().to_str().unwrap(),
            "Accept"
        );

        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let text = std::str::from_utf8(&body).unwrap();
        assert!(text.starts_with("<!-- This is a verso document. verso-api-version: 1"));
        assert!(text.contains("# Test Doc"));

        // Accept: text/html — URL still wins
        let resp = router
            .oneshot(
                Request::get("/index.md")
                    .header("Accept", "text/html")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            ct.contains("text/markdown"),
            "URL pins format; expected markdown, got: {}",
            ct
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_ui_files_are_not_negotiated() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let single = build_router(DocRegistry::single(store));
        let folder = DocRegistry::new(discover_folder(&root).unwrap(), ServeScope::Folder);
        let folder = build_router(folder);
        let get = |router: &Router, path: &str, accept: Option<&str>| {
            let mut request = Request::get(path);
            if let Some(accept) = accept {
                request = request.header("Accept", accept);
            }
            let request = request.body(axum::body::Body::empty()).unwrap();
            let router = router.clone();
            async move {
                let resp = router.oneshot(request).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let content_type = resp.headers()["content-type"].to_str().unwrap().to_string();
                let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
                (content_type, body)
            }
        };

        let icon = UI_DIST.get_file("favicon.svg").unwrap().contents();
        for router in [&single, &folder] {
            for accept in [
                Some("image/svg+xml,image/*,*/*;q=0.8"),
                None,
                Some("text/html"),
                Some("application/json"),
                Some("text/markdown"),
            ] {
                let (content_type, body) = get(router, "/favicon.svg", accept).await;
                assert_eq!(content_type, "image/svg+xml", "Accept: {accept:?}");
                assert_eq!(body, icon, "Accept: {accept:?}");
            }

            // The page itself still depends on `Accept`.
            for (path, accept, expected) in [
                ("/index.html", None, "text/markdown"),
                ("/index.html", Some("application/json"), "application/json"),
                ("/index.html", Some("text/html"), "text/html"),
                ("/index.html/", None, "text/markdown"),
            ] {
                let (content_type, _) = get(router, path, accept).await;
                assert!(
                    content_type.starts_with(expected),
                    "{path}, Accept: {accept:?}, got: {content_type}"
                );
            }
        }

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_content_negotiation_html() {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::get("/")
                    .header(
                        "Accept",
                        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                    )
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // SPA (index.html) or 404 if UI not built — but Content-Type should not be text/markdown
        let ct = resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(
            !ct.contains("text/markdown"),
            "expected html or plain text, got: {}",
            ct
        );
        // Vary header should be present
        assert_eq!(
            resp.headers().get("vary").unwrap().to_str().unwrap(),
            "Accept"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_content_negotiation_json_takes_priority_over_html() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::get("/")
                    .header("Accept", "application/json,text/html")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(ct.contains("application/json"), "got: {}", ct);

        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json.get("content").is_some());

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_content_negotiation_skipped_in_workspace_mode() {
        // Workspace mode does not do content negotiation on / — the SPA handles it.
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let doc_dir = root.join("doc-a");
        fs::create_dir_all(&doc_dir).unwrap();
        init_doc(&doc_dir);

        let docs = discover_workspace(&root).unwrap();
        let state = DocRegistry::new(docs, ServeScope::Workspace);
        let router = build_router(state);

        // */* in workspace mode should NOT return text/markdown
        let resp = router
            .oneshot(
                Request::get("/")
                    .header("Accept", "*/*")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let ct = resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(
            !ct.contains("text/markdown"),
            "workspace mode should not serve markdown for */*; got: {}",
            ct
        );

        fs::remove_dir_all(&root).unwrap();
    }

    /// The served document at `path`.
    fn doc_at(registry: &DocRegistry, path: &str) -> Arc<DocRuntime> {
        registry.find_by_path(path).unwrap()
    }

    /// Initialize document `<stem>.md` in `dir` with `content`.
    fn init_named_doc(dir: &Path, stem: &str, content: &str) {
        Store::init(dir, stem).unwrap();
        let store = Store::open_for_file(&dir.join(format!("{stem}.md"))).unwrap();
        store.overwrite_working_copy(content).unwrap();
    }

    #[test]
    fn test_watched_doc_routes_paths_to_their_document() {
        let root = tmp_dir();
        init_named_doc(&root, "demo", "# Demo\n");
        init_named_doc(&root, "spec", "# Spec\n");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        init_named_doc(&sub, "spec", "# Nested spec\n");

        let state = DocRegistry::new(discover_workspace(&root).unwrap(), ServeScope::Workspace);
        let docs: Vec<WatchedDoc> = state.list().into_iter().map(WatchedDoc::new).collect();
        let paths: Vec<&str> = docs.iter().map(|d| d.doc.path.as_str()).collect();
        assert_eq!(paths, vec!["demo", "spec", "sub/spec"]);
        let (demo, spec, nested) = (&docs[0], &docs[1], &docs[2]);

        let resolved = fs::canonicalize(&root).unwrap();
        for base in [root.clone(), resolved] {
            assert!(spec.owns(&base.join("spec.md")));
            assert!(spec.owns(&base.join(".verso.spec/comments.jsonl")));
            assert!(spec.is_head(&base.join(".verso.spec/HEAD")));
            assert!(!demo.owns(&base.join("spec.md")));
            assert!(!demo.is_head(&base.join(".verso.spec/HEAD")));
            // A same-named document in another directory is a different one.
            assert!(!spec.owns(&base.join("sub/spec.md")));
            assert!(nested.owns(&base.join("sub/spec.md")));
            // Unrelated files next to the documents belong to none.
            assert!(!docs.iter().any(|d| d.owns(&base.join("notes.txt"))));
            assert!(!docs.iter().any(|d| d.owns(&base.join("spec.md.swp"))));
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_watched_doc_matches_symlinked_working_copy() {
        let root = tmp_dir();
        let elsewhere = tmp_dir();
        init_named_doc(&root, "demo", "# Demo\n");
        fs::write(root.join("source.md"), "# Source\n").unwrap();
        fs::write(elsewhere.join("far.md"), "# Far\n").unwrap();
        let resolved_root = fs::canonicalize(&root).unwrap();

        // Sibling target: matched, and no extra directory to watch.
        fs::remove_file(root.join("demo.md")).unwrap();
        std::os::unix::fs::symlink(root.join("source.md"), root.join("demo.md")).unwrap();
        let store = Arc::new(Store::open_for_file(&root.join("demo.md")).unwrap());
        let doc = WatchedDoc::new(
            DocRegistry::single(store.clone())
                .default_doc()
                .unwrap()
                .clone(),
        );
        assert!(doc.owns(&resolved_root.join("source.md")));
        assert!(doc.owns(&root.join("demo.md")));
        assert_eq!(doc.wc_target_dir, None);

        // Target in another directory: matched, and that directory is watched.
        fs::remove_file(root.join("demo.md")).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("far.md"), root.join("demo.md")).unwrap();
        let doc = WatchedDoc::new(DocRegistry::single(store).default_doc().unwrap().clone());
        let far = fs::canonicalize(elsewhere.join("far.md")).unwrap();
        assert!(doc.owns(&far));
        assert_eq!(doc.wc_target_dir.as_deref(), far.parent());

        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&elsewhere).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_watched_doc_matches_store_below_symlinked_dir() {
        let root = tmp_dir();
        let elsewhere = tmp_dir();
        init_named_doc(&elsewhere, "spec", "# Spec\n");
        std::os::unix::fs::symlink(&elsewhere, root.join("docs")).unwrap();
        let root = root.join("docs");

        let store = Arc::new(Store::open_for_file(&root.join("spec.md")).unwrap());
        let doc = WatchedDoc::new(DocRegistry::single(store).default_doc().unwrap().clone());
        let resolved = fs::canonicalize(elsewhere.join(".verso.spec")).unwrap();
        assert!(doc.owns(&resolved.join("comments.jsonl")));
        assert!(doc.is_review_log(&resolved.join("comments.jsonl")));
        assert!(doc.is_review_log(&root.join(".verso.spec/comments.jsonl")));
        assert!(!doc.is_review_log(&resolved.join("HEAD")));
        assert!(doc.is_head(&resolved.join("HEAD")));
        assert!(doc.is_head(&root.join(".verso.spec/HEAD")));

        fs::remove_dir_all(root.parent().unwrap()).unwrap();
        fs::remove_dir_all(&elsewhere).unwrap();
    }

    /// Wait for a `doc` broadcast with this content and head. Earlier
    /// writes can produce late duplicate events, so others are skipped.
    async fn recv_doc_msg(
        rx: &mut broadcast::Receiver<String>,
        content: &str,
        head: Option<&str>,
    ) -> serde_json::Value {
        tokio::time::timeout(ARRIVES, async {
            loop {
                let msg: serde_json::Value =
                    serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
                if msg["type"] == "doc"
                    && msg["content"] == content
                    && msg["head"] == serde_json::json!(head)
                {
                    return msg;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no doc message with content {content:?} and head {head:?}"))
    }

    /// Wait for a `review` broadcast. One write can produce events in separate
    /// debounce batches, so others are skipped.
    async fn recv_review_msg(rx: &mut broadcast::Receiver<String>) {
        tokio::time::timeout(ARRIVES, async {
            loop {
                let msg: serde_json::Value =
                    serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
                if msg["type"] == "review" {
                    return;
                }
            }
        })
        .await
        .expect("no review message")
    }

    /// A store that is moved into place whole, as by `unpack --force`, has no
    /// event of its own for `HEAD`.
    #[tokio::test]
    async fn test_a_replaced_store_signals_a_sync() {
        use std::time::Duration;

        let root = tempfile::tempdir().unwrap();
        init_doc(root.path());
        let staging = tempfile::tempdir().unwrap();
        init_doc(staging.path());
        let registry = DocRegistry::new(discover_folder(root.path()).unwrap(), ServeScope::Folder);
        let doc = registry.default_doc().unwrap().clone();
        let mut messages = doc.tx.subscribe();
        let (push_tx, mut push_rx) = tokio::sync::mpsc::channel::<()>(16);
        start_watcher(&registry, Some(push_tx)).unwrap();
        // The watch can take a moment to go live.
        tokio::time::timeout(Duration::from_secs(60), async {
            for n in 0.. {
                fs::write(root.path().join("document.md"), format!("# {n}\n")).unwrap();
                let message = tokio::time::timeout(Duration::from_millis(500), messages.recv());
                if message.await.is_ok() {
                    return;
                }
            }
        })
        .await
        .expect("watcher never went live");
        // Signals for the first store's own files.
        while let Ok(signal) = tokio::time::timeout(Duration::from_secs(2), push_rx.recv()).await {
            signal.unwrap();
        }

        let dir = doc.store.verso_dir();
        fs::rename(&dir, staging.path().join("old")).unwrap();
        fs::rename(staging.path().join(".verso.document"), &dir).unwrap();
        tokio::time::timeout(Duration::from_secs(60), push_rx.recv())
            .await
            .expect("the new store should signal a sync");
    }

    #[tokio::test]
    async fn test_watcher_refreshes_every_folder_document() {
        let root = tmp_dir();
        init_named_doc(&root, "demo", "# Demo\n");
        init_named_doc(&root, "spec", "# Spec\n");

        let state = DocRegistry::new(discover_folder(&root).unwrap(), ServeScope::Folder);
        let (demo, spec) = (doc_at(&state, "demo"), doc_at(&state, "spec"));
        let (mut demo_rx, mut spec_rx) = (demo.tx.subscribe(), spec.tx.subscribe());
        let (push_tx, mut push_rx) = tokio::sync::mpsc::channel::<()>(16);
        start_watcher(&state, Some(push_tx)).unwrap();
        // The OS watch can take a moment to go live (FSEvents latency), so
        // probe with writes until one is broadcast rather than sleeping a
        // fixed time. Later assertions filter on content, so a late probe
        // event can't satisfy them.
        tokio::time::timeout(ARRIVES, async {
            for n in 0.. {
                fs::write(root.join("spec.md"), format!("# probe {n}\n")).unwrap();
                let probe = tokio::time::timeout(std::time::Duration::from_millis(500), async {
                    loop {
                        let msg: serde_json::Value =
                            serde_json::from_str(&spec_rx.recv().await.unwrap()).unwrap();
                        if msg["type"] == "doc" {
                            return;
                        }
                    }
                });
                if probe.await.is_ok() {
                    return;
                }
            }
        })
        .await
        .expect("watcher never went live");

        // Each document's edit goes to its own clients.
        fs::write(root.join("spec.md"), "# Spec edited\n").unwrap();
        recv_doc_msg(&mut spec_rx, "# Spec edited\n", None).await;
        assert!(demo_rx.try_recv().is_err(), "demo was not edited");
        fs::write(root.join("demo.md"), "# Demo edited\n").unwrap();
        recv_doc_msg(&mut demo_rx, "# Demo edited\n", None).await;

        // A comment written outside the server (the CLI appends to
        // comments.jsonl) sends `review`, so open pages refetch comments and suggestions.
        let spec_log = root.join(".verso.spec/comments.jsonl");
        let mut f = fs::OpenOptions::new().append(true).open(&spec_log).unwrap();
        std::io::Write::write_all(&mut f, b"\n").unwrap();
        drop(f);
        recv_review_msg(&mut spec_rx).await;
        let demo_log = root.join(".verso.demo/comments.jsonl");
        let mut f = fs::OpenOptions::new().append(true).open(&demo_log).unwrap();
        std::io::Write::write_all(&mut f, b"\n").unwrap();
        drop(f);
        recv_review_msg(&mut demo_rx).await;

        // --sync covers the default document only: another document's commit
        // doesn't signal a push, the default document's does. The watcher
        // signals a push before broadcasting, so once the broadcast for the
        // HEAD write arrives, any push it caused is already queued.
        spec.store.write_head("rev-spec").unwrap();
        recv_doc_msg(&mut spec_rx, "# Spec edited\n", Some("rev-spec")).await;
        assert!(
            push_rx.try_recv().is_err(),
            "spec HEAD must not trigger a push"
        );
        demo.store.write_head("rev-demo").unwrap();
        tokio::time::timeout(ARRIVES, push_rx.recv())
            .await
            .expect("default HEAD change should signal a push");

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_discover_folder_skips_subdirectories() {
        let root = tmp_dir();
        init_named_doc(&root, "demo", "# Demo\n");
        init_named_doc(&root, "spec", "# Spec\n");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        init_doc(&sub);

        let docs = discover_folder(&root).unwrap();
        let mut keys: Vec<&String> = docs.keys().collect();
        keys.sort();
        assert_eq!(keys, vec!["demo", "spec"]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_folder_mode_lists_docs_and_negotiates_default_at_root() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_named_doc(&root, "spec", "# Spec\n");
        init_named_doc(&root, "demo", "# Demo\n");

        let state = DocRegistry::new(discover_folder(&root).unwrap(), ServeScope::Folder);
        assert_eq!(
            state.default_doc().unwrap().store.stem,
            "demo",
            "default is first alphabetically"
        );
        let spec_page = doc_at(&state, "spec").page_path();
        let router = build_router(state);

        let resp = router
            .clone()
            .oneshot(
                Request::get("/api/workspace")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let entries: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let paths: Vec<&str> = entries
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, vec!["demo", "spec"]);
        assert_eq!(entries[0]["default"], true);

        // `/` still answers non-browser clients with the default document.
        let resp = router
            .clone()
            .oneshot(
                Request::get("/")
                    .header("Accept", "text/markdown")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], b"# Demo\n");

        // Another document's page is the SPA.
        let resp = router
            .oneshot(
                Request::get(spec_page)
                    .header("Accept", "text/html")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp.headers()["content-type"].to_str().unwrap().to_string();
        assert!(ct.starts_with("text/html"), "got {ct}");

        fs::remove_dir_all(&root).unwrap();
    }

    /// A document's HTML and SVG files can't run script in this server's
    /// origin, from either route that serves them, behind the guard that adds
    /// its own policy to every response.
    #[tokio::test]
    async fn test_active_document_files_are_sandboxed() {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_named_doc(&root, "readme", "# Readme\n");
        let assets = root.join("assets");
        fs::create_dir_all(&assets).unwrap();
        for name in ["a.html", "a.svg", "a.xhtml", "a.png", "a.pdf"] {
            fs::write(assets.join(name), b"x").unwrap();
        }
        let store = Arc::new(Store::open_for_file(&root.join("readme.md")).unwrap());
        let single = build_router(DocRegistry::single(store));
        let workspace = build_router(DocRegistry::workspace(
            discover_workspace(&root).unwrap(),
            &root,
        ));

        for (router, base) in [(single, "/assets"), (workspace, "/d/assets")] {
            let router = crate::guard::protect_for_test(router);
            for (name, sandboxed) in [
                ("a.html", true),
                ("a.svg", true),
                ("a.xhtml", true),
                ("a.png", false),
                ("a.pdf", false),
            ] {
                let uri = format!("{base}/{name}");
                let resp = router
                    .clone()
                    .oneshot(
                        Request::get(&uri)
                            .header("Host", "localhost:4900")
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK, "{uri}");
                assert_eq!(resp.headers()["x-content-type-options"], "nosniff", "{uri}");
                let csp: Vec<_> = resp
                    .headers()
                    .get_all("content-security-policy")
                    .iter()
                    .collect();
                assert_eq!(csp.len(), 1, "{uri}");
                let csp = csp[0].to_str().unwrap();
                assert!(csp.ends_with("frame-ancestors 'none'"), "{uri}: {csp}");
                assert_eq!(csp.starts_with(SANDBOX_CSP), sandboxed, "{uri}: {csp}");
            }
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// `?rev=` at an asset's address: the file as that revision recorded it, at
    /// every address that has assets, and never the one on disk.
    #[tokio::test]
    async fn test_asset_of_revision() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_named_doc(&root, "readme", "# Readme\n");
        let store = Arc::new(Store::open_for_file(&root.join("readme.md")).unwrap());
        let text = "![](assets/c%20d.png) ![](assets/e%20f.png) ![](assets/e%2520f.png)\n\
                    ![](assets/./g%20h.png) ![](assets/g%2520h.png)\n";
        let content_hash = canon::content_hash(text);
        store.store_object(&content_hash, text.as_bytes()).unwrap();
        let commit = |files: &[(&str, &str)]| {
            let mut assets = Vec::new();
            for (path, bytes) in files {
                let (hash, size) = objects::compute_asset_hash(bytes.as_bytes());
                store.store_asset_blob(&hash, bytes.as_bytes()).unwrap();
                let path = path.to_string();
                assets.push(objects::AssetEntry { path, hash, size });
            }
            let rev = Revision {
                rev_id: Revision::compute_id(&[], "test", None, &content_hash, &assets),
                parents: vec![],
                contributor: "test".to_string(),
                message: None,
                content_hash: content_hash.clone(),
                assets,
                created_at: "2025-01-02T00:00:00.000Z".to_string(),
                session: None,
            };
            store.store_revision(&rev).unwrap();
            rev.rev_id
        };
        let old = commit(&[
            ("assets/./both.png", "with a dot"),
            ("assets/./dot.png", "dot"),
            ("assets/./g%20h.png", "the file of g%2520h.png"),
            ("assets/a b.svg", "<svg>old</svg>"),
            ("assets/a%20b.svg", "recorded undecoded"),
            ("assets/both.png", "without a dot"),
            ("assets/c%20d.png", "recorded undecoded"),
            ("assets/e%20f.png", "the file of e%2520f.png"),
            ("assets/lost.png", "lost"),
            ("assets/page.html", "<script>"),
            ("assets/removed.png", "removed"),
        ]);
        let head = commit(&[("assets/a b.svg", "<svg>new</svg>")]);
        store.write_head(&head).unwrap();
        let blob =
            |text: &str| store.asset_blob_path(&objects::compute_asset_hash(text.as_bytes()).0);
        fs::remove_file(blob("lost")).unwrap();
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::write(root.join("assets/a b.svg"), "<svg>uncommitted</svg>").unwrap();
        for name in ["lost.png", "untracked.png"] {
            fs::write(root.join("assets").join(name), "on disk").unwrap();
        }

        let single = build_router(DocRegistry::single(store.clone()));
        let workspace = DocRegistry::workspace(discover_workspace(&root).unwrap(), &root);
        let page = doc_at(&workspace, "readme").page_path();
        let workspace = build_router(workspace);
        let addresses = [
            (single, "/assets".to_string()),
            (workspace.clone(), format!("{page}/assets")),
            (workspace, "/d/assets".to_string()),
        ];
        let get = |router: &Router, uri: String| {
            let router = crate::guard::protect_for_test(router.clone());
            async move {
                let req = Request::get(&uri)
                    .header("Host", "localhost:4900")
                    .header("Accept", "image/png,image/*;q=0.8,*/*;q=0.5")
                    .body(axum::body::Body::empty())
                    .unwrap();
                let (parts, body) = router.oneshot(req).await.unwrap().into_parts();
                let body = to_bytes(body, usize::MAX).await.unwrap();
                let body = String::from_utf8_lossy(&body).to_string();
                (parts.status, parts.headers, body)
            }
        };
        for (router, base) in &addresses {
            for (file, rev, id, text, sandboxed) in [
                ("a%20b.svg", &old[..], &old, "<svg>old</svg>", true),
                ("a%20b.svg", &old[..8], &old, "<svg>old</svg>", true),
                ("a%20b.svg", &head[..], &head, "<svg>new</svg>", true),
                ("page.html", &old[..], &old, "<script>", true),
                ("removed.png", &old[..], &old, "removed", false),
                // Recorded as `assets/./dot.png`. Browsers drop the `.`.
                ("dot.png", &old[..], &old, "dot", false),
                // Recorded as `assets/c%20d.png`, as the text has it.
                ("c%20d.png", &old[..], &old, "recorded undecoded", false),
                ("c%2520d.png", &old[..], &old, "recorded undecoded", false),
                ("./dot.png", &old[..], &old, "dot", false),
                // Recorded as `assets/./both.png` too.
                ("both.png", &old[..], &old, "without a dot", false),
                (
                    "e%2520f.png",
                    &old[..],
                    &old,
                    "the file of e%2520f.png",
                    false,
                ),
                (
                    "g%2520h.png",
                    &old[..],
                    &old,
                    "the file of g%2520h.png",
                    false,
                ),
            ] {
                let uri = format!("{base}/{file}?x=1&rev={rev}");
                let (status, headers, body) = get(router, uri.clone()).await;
                assert_eq!((status, body.as_str()), (StatusCode::OK, text), "{uri}");
                assert_eq!(headers[REVISION_HEADER], id.as_str(), "{uri}");
                assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
                let csp = headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
                assert_eq!(csp.starts_with(SANDBOX_CSP), sandboxed, "{uri}: {csp}");
            }
            let twice = format!("{old}&rev={old}");
            for (file, rev, expected) in [
                ("removed.png", &head[..], StatusCode::NOT_FOUND),
                ("untracked.png", &old[..], StatusCode::NOT_FOUND),
                ("lost.png", &old[..], StatusCode::NOT_FOUND),
                // The text shows this file too, and it wasn't there.
                ("e%20f.png", &old[..], StatusCode::NOT_FOUND),
                ("g%20h.png", &old[..], StatusCode::NOT_FOUND),
                ("a%20b.svg", "ffffffff", StatusCode::NOT_FOUND),
                ("a%20b.svg", &content_hash[..], StatusCode::NOT_FOUND),
                ("a%20b.svg", &old[..7], StatusCode::BAD_REQUEST),
                ("a%20b.svg", "", StatusCode::BAD_REQUEST),
                ("a%20b.svg", &twice[..], StatusCode::BAD_REQUEST),
            ] {
                let uri = format!("{base}/{file}?rev={rev}");
                let (status, _, body) = get(router, uri.clone()).await;
                // An address by path names no document, whose error it could give.
                let expected = match base.as_str() {
                    "/d/assets" => StatusCode::NOT_FOUND,
                    _ => expected,
                };
                assert_eq!(status, expected, "{uri}: {body}");
                assert!(
                    !body.contains("<svg>") && !body.contains("on disk"),
                    "{body}"
                );
            }
            let (_, headers, body) = get(router, format!("{base}/a%20b.svg?x=1")).await;
            assert_eq!(body, "<svg>uncommitted</svg>");
            assert!(headers.get(REVISION_HEADER).is_none());
        }

        // A browser that opens the address itself.
        for (_, base) in &addresses[1..] {
            let uri = format!("{base}/untracked.png?rev={old}");
            let req = Request::get(uri).header("Accept", "text/html");
            let req = req.body(axum::body::Body::empty()).unwrap();
            let resp = addresses[1].0.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{base}");
        }

        // The revision's list decides, whatever directories are configured now.
        let (router, base) = &addresses[1];
        let mut config = store.read_config().unwrap();
        config.document.assets_dirs = Some(vec!["media".to_string()]);
        store.write_config(&config).unwrap();
        let uri = format!("{base}/removed.png?rev={old}");
        assert_eq!(get(router, uri.clone()).await.2, "removed");
        // A damaged blob is as good as none.
        fs::write(blob("removed"), "remo").unwrap();
        assert_eq!(get(router, uri).await.0, StatusCode::NOT_FOUND);

        // How the web page knows that it can ask for these.
        let (_, _, body) = get(router, format!("{page}/api/revisions/{old}")).await;
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["assets_by_rev"], true);
        assert_eq!(json["rev_id"], old.as_str());
        fs::remove_dir_all(&root).unwrap();
    }

    /// A document's asset can't replace the app's own script by having its name.
    #[tokio::test]
    async fn test_document_asset_cannot_replace_app_script() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let script = UI_DIST
            .get_dir("assets")
            .unwrap()
            .files()
            .find(|f| f.path().extension().is_some_and(|e| e == "js"))
            .unwrap();
        let root = tmp_dir();
        init_named_doc(&root, "readme", "# Readme\n");
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::write(root.join(script.path()), b"document script").unwrap();

        let store = Arc::new(Store::open_for_file(&root.join("readme.md")).unwrap());
        let resp = build_router(DocRegistry::single(store))
            .oneshot(
                Request::get(format!("/{}", script.path().display()))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert!(body == script.contents(), "served the document's file");
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_workspace_serves_relative_assets_under_d() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_named_doc(&root, "readme", "# Readme\n");
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::write(root.join("assets/top.png"), b"top").unwrap();
        let designs = root.join("designs");
        fs::create_dir_all(designs.join("assets")).unwrap();
        init_named_doc(&designs, "auth", "# Auth\n");
        fs::write(designs.join("assets/flow.svg"), b"<svg/>").unwrap();
        fs::write(designs.join("notes.txt"), b"not an asset").unwrap();

        let state = DocRegistry::workspace(discover_workspace(&root).unwrap(), &root);
        let router = build_router(state);
        let get = |uri: &str| {
            let router = router.clone();
            let req = Request::get(uri)
                .header("Accept", "image/*")
                .body(axum::body::Body::empty())
                .unwrap();
            async move { router.oneshot(req).await.unwrap() }
        };

        // Root-level doc at /d/readme: `assets/top.png` → /d/assets/top.png
        let resp = get("/d/assets/top.png").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["content-type"], "image/png");
        assert_eq!(
            &to_bytes(resp.into_body(), usize::MAX).await.unwrap()[..],
            b"top"
        );

        // Nested doc at /d/designs/auth: `assets/flow.svg` → /d/designs/assets/flow.svg
        let resp = get("/d/designs/assets/flow.svg").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["content-type"], "image/svg+xml");
        assert_eq!(
            &to_bytes(resp.into_body(), usize::MAX).await.unwrap()[..],
            b"<svg/>"
        );

        // Files outside an assets directory, stores, and traversal are never
        // served; the SPA answers instead.
        for uri in [
            "/d/designs/notes.txt",
            "/d/designs/.verso.auth/HEAD",
            "/d/designs/assets/../auth.md",
            "/d/designs/assets/missing.png",
        ] {
            let resp = get(uri).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            assert!(
                !body.starts_with(b"# Auth") && !body.starts_with(b"not an asset"),
                "{uri} served a document file"
            );
            assert!(
                !String::from_utf8_lossy(&body).contains("verso-rev"),
                "{uri}"
            );
        }

        // A browser landing on an unknown /d/ path gets the SPA's not-found page.
        let resp = router
            .clone()
            .oneshot(
                Request::get("/d/designs/assets/missing.png")
                    .header("Accept", "text/html")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        fs::remove_dir_all(&root).unwrap();
    }

    /// `../` links reach assets directories with no document next to them, and
    /// nothing else in the workspace.
    #[tokio::test]
    async fn test_workspace_serves_assets_without_a_document_beside_them() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let tmp = tmp_dir();
        let root = tmp.join("ws");
        let write = |path: &str| {
            let file = tmp.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, path).unwrap();
        };
        fs::create_dir_all(root.join("designs")).unwrap();
        fs::create_dir_all(root.join("guides")).unwrap();
        init_named_doc(&root.join("designs"), "spec", "# Spec\n");
        init_named_doc(&root.join("guides"), "intro", "# Intro\n");
        for dir in ["docs", "gallery/media"] {
            fs::create_dir_all(root.join(dir)).unwrap();
            init_named_doc(&root.join(dir), "page", "# Page\n");
        }
        fs::create_dir_all(root.join("designs/sub")).unwrap();
        init_named_doc(&root.join("designs/sub"), "deep", "# Deep\n");
        for (doc, dirs) in [
            (
                "designs/spec.md",
                &[
                    "",
                    "assets",
                    "./media/img/",
                    "docs",
                    "data",
                    "target",
                    "vendored",
                ][..],
            ),
            ("designs/sub/deep.md", &["figs"]),
        ] {
            let store = Store::open_for_file(&root.join(doc)).unwrap();
            let mut config = store.read_config().unwrap();
            config.document.assets_dir = None;
            config.document.assets_dirs = Some(dirs.iter().map(|d| d.to_string()).collect());
            store.write_config(&config).unwrap();
        }

        let served = [
            "assets/x.png",
            "assets/deep/y.png",
            // Skipped names only matter above the assets directory.
            "assets/target/t.png",
            "shared/assets/z.png",
            "media/img/a.png",
            "data/d.png",
            "figs/f.png",
        ];
        let mut refused = vec![
            // Not in an assets directory, or only partly named like one.
            "secret.txt",
            "shared/secret.txt",
            "media/secret.txt",
            "myassets/x.png",
            // Listed by `designs/spec.md`, but not above it.
            "guides/media/img/b.png",
            "svc/billing/data/customers.csv",
            // Listed by `designs/sub/deep.md`, but `designs/spec.md` sits
            // beside it and doesn't list it.
            "designs/figs/g.png",
            // Documents live in these, whatever `designs/spec.md` lists.
            "docs/secret.txt",
            "docs/private/secret.txt",
            "gallery/media/img/c.png",
            // Dot-paths, and directories a workspace leaves out.
            "assets/.private/key",
            "assets/.env",
            ".hidden/assets/x.png",
            "node_modules/pkg/assets/x.png",
            "target/assets/x.png",
            // Even if `assets_dirs` names one.
            "target/debug/out.txt",
        ];
        for path in served.iter().chain(&refused) {
            write(&format!("ws/{path}"));
        }
        write("outside/assets/x.png");
        refused.extend([
            "designs/.verso.spec/HEAD",
            // The same directory where the filesystem ignores case.
            "Designs/figs/g.png",
            "Docs/secret.txt",
            "Node_Modules/pkg/assets/x.png",
            "assets",
            "assets/missing.png",
            "assets/../secret.txt",
            "assets/..%2Fsecret.txt",
            "assets/%2e%2e/secret.txt",
            "../outside/assets/x.png",
            "..%2Foutside%2Fassets%2Fx.png",
            "%2Fassets/x.png",
        ]);
        #[cfg(unix)]
        {
            for (target, link) in [
                ("outside/assets/x.png", "assets/link.png"),
                ("ws/secret.txt", "assets/secret.txt"),
                ("ws/assets/.private", "assets/pub"),
                ("ws/designs/.verso.spec", "assets/store"),
                ("outside", "out"),
                ("outside/assets", "linked/assets"),
                ("ws/.hidden", "visible"),
                ("ws/node_modules/pkg", "pkg"),
                ("ws/shared", "shared/sub/assets"),
                ("ws/designs", "alias"),
                ("ws/node_modules/pkg", "vendored"),
                ("ws/target/debug", "built/assets"),
            ] {
                let link = root.join(link);
                fs::create_dir_all(link.parent().unwrap()).unwrap();
                std::os::unix::fs::symlink(tmp.join(target), link).unwrap();
            }
            refused.extend([
                "assets/link.png",
                "assets/secret.txt",
                "assets/pub/key",
                "assets/store/HEAD",
                "out/assets/x.png",
                "linked/assets/x.png",
                "visible/assets/x.png",
                "pkg/assets/x.png",
                "shared/sub/assets/secret.txt",
                "alias/figs/g.png",
                "vendored/assets/x.png",
                "built/assets/out.txt",
            ]);
        }

        let router = build_router(DocRegistry::workspace(
            discover_workspace(&root).unwrap(),
            &root,
        ));
        let get = |path: &str| {
            let router = router.clone();
            let req = Request::get(format!("/d/{path}"))
                .body(axum::body::Body::empty())
                .unwrap();
            async move { router.oneshot(req).await.unwrap() }
        };
        for path in served {
            let resp = get(path).await;
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            assert_eq!(resp.headers()["content-type"], "image/png", "{path}");
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            assert_eq!(body, format!("ws/{path}"));
        }
        for path in refused {
            assert_eq!(get(path).await.status(), StatusCode::NOT_FOUND, "{path}");
        }
        // A link's spelling works here if it works on disk.
        for path in ["Assets/x.png", "Media/IMG/a.png"] {
            let expected = match root.join(path).exists() {
                true => StatusCode::OK,
                false => StatusCode::NOT_FOUND,
            };
            assert_eq!(get(path).await.status(), expected, "{path}");
        }

        // A document being written doesn't hold up a file request.
        let locks: Vec<_> = ["designs/spec.md", "docs/page.md", "guides/intro.md"]
            .map(|doc| Store::open_for_file(&root.join(doc)).unwrap())
            .into_iter()
            .map(|store| {
                let (locked, wait) = std::sync::mpsc::channel();
                let (release, released) = std::sync::mpsc::channel::<()>();
                // On its own thread: the lock is re-entrant within one.
                let thread = std::thread::spawn(move || {
                    let _guard = store.lock().unwrap();
                    locked.send(()).unwrap();
                    // Until `release` is dropped, also by a failed assertion.
                    let _ = released.recv();
                });
                wait.recv().unwrap();
                (release, thread)
            })
            .collect();
        let start = std::time::Instant::now();
        assert_eq!(get("assets/x.png").await.status(), StatusCode::OK);
        assert!(start.elapsed() < crate::catalog::FULL_LOCK_WAIT);
        for (release, thread) in locks {
            drop(release);
            thread.join().unwrap();
        }

        fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn test_linked_paths_resolve_like_the_ui() {
        let links =
            |markdown: &str, target: &str| linked_paths(markdown, &["p", "docs"]).contains(target);
        for markdown in [
            "![](../assets/a.png)",
            "![alt](./../assets/./a.png?v=1#top \"title\")",
            "![](../../p/assets/a.png)",
            "[a](../assets/a.png)",
            "![a][ref]\n\n[ref]: ../assets/a.png",
            "| x |\n|---|\n| ![](../assets/a.png) |",
            "text <img src=\"../assets/a.png\"> text",
            "<p>\n<img alt='x'\n  src='../assets/a.png'>\n</p>",
            "<img src=../assets/a.png>",
            "<IMG alt = 'a > b' hidden SRC = '../assets/a.png'/>",
            "<!-- note --><a href='../assets/a.png'>a</a>",
            "<div>\n</div>\n\ntext <br/> <img src='../assets/a.png'>",
            "x[^1]\n\n[^1]: ![](../assets/a.png)",
            "x[^1]\n\n[^1]: text\n\n    ![](../assets/a.png)",
        ] {
            assert!(links(markdown, "p/assets/a.png"), "{markdown}");
        }
        assert!(links("![](../assets/my%20a.png)", "p/assets/my a.png"));
        assert!(links("![](<../assets/my a.png>)", "p/assets/my a.png"));
        assert!(links(
            "<img src=\"../assets/bob's a.png\">",
            "p/assets/bob's a.png"
        ));
        for escaped in ["&amp;", "&#38;", "&#x26;", "&"] {
            let html = format!("<img src='../assets/a{escaped}b.png'>");
            assert!(links(&html, "p/assets/a&b.png"), "{html}");
        }
        assert!(links(
            "<img src='../assets/&eacute;.png'>",
            "p/assets/é.png"
        ));
        for markdown in [
            "../assets/a.png",
            "`![](../assets/a.png)`",
            "```\n![](../assets/a.png)\n```",
            "![](assets/a.png)",
            "![](/../assets/a.png)",
            "![](../../assets/a.png)",
            "![](../assets/a.png.bak)",
            "![](https://example.org/../../../../assets/a.png)",
            "<https://example.org/../../../../assets/a.png>",
            "<img src='https://example.org/../../../../assets/a.png'>",
            "![](//example.org/../../../../assets/a.png)",
            "<!-- ../assets/a.png -->",
            "<!-- <img src='../assets/a.png'> -->",
            "<div>\n<!--\n\n<img src='../assets/a.png'>\n\n-->\n</div>",
            "<img alt='../assets/a.png'>",
            "<img data-src='../assets/a.png'>",
            "<img alt=\"src='../assets/a.png'\">",
            "<img src='x.png' src='../assets/a.png'>",
            "<div>\n<img src='../assets/a.png'\n",
        ] {
            assert!(!links(markdown, "p/assets/a.png"), "{markdown}");
        }
    }

    #[tokio::test]
    async fn test_workspace_assets_refuse_doc_dir_and_symlink_escape() {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_named_doc(&root, "readme", "# Readme\n");
        // assets_dirs = [""]: the document's own directory.
        let store = Store::open_for_file(&root.join("readme.md")).unwrap();
        let mut config = store.read_config().unwrap();
        config.document.assets_dir = None;
        config.document.assets_dirs = Some(vec![String::new(), "assets".to_string()]);
        store.write_config(&config).unwrap();
        fs::write(root.join("secret.txt"), b"secret").unwrap();
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::write(root.join("outside.txt"), b"outside").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("outside.txt"), root.join("assets/link.txt")).unwrap();
        // A store inside the assets dir, reached through a symlink whose own
        // name has no dot (`assets/pub -> assets/.verso.inner`).
        fs::create_dir_all(root.join("assets/.verso.inner")).unwrap();
        fs::write(root.join("assets/.verso.inner/config.toml"), b"private").unwrap();
        fs::write(root.join("assets/.verso.inner/HEAD"), b"private").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("assets/.verso.inner"), root.join("assets/pub"))
            .unwrap();

        let state = DocRegistry::workspace(discover_workspace(&root).unwrap(), &root);
        let page = state.default_doc().unwrap().page_path();
        let router = build_router(state);
        for uri in [
            "secret.txt",
            "outside.txt",
            ".verso.readme/HEAD",
            "assets/link.txt",
            "assets/pub/config.toml",
            "assets/pub/HEAD",
            "assets/..%2Fsecret.txt",
        ] {
            // By local ID, and relative to the served directory.
            for uri in [format!("{page}/{uri}"), format!("/d/{uri}")] {
                let resp = router
                    .clone()
                    .oneshot(Request::get(&uri).body(axum::body::Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
            }
        }

        fs::remove_dir_all(&root).unwrap();
    }

    /// The files that HEAD records are shown, wherever they are and however their
    /// paths are spelled, but not what is beside them.
    #[tokio::test]
    async fn test_live_assets_recorded_by_head() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_named_doc(&root, "readme", "# Readme\n");
        let store = Store::open_for_file(&root.join("readme.md")).unwrap();
        let mut config = store.read_config().unwrap();
        config.document.assets_dir = None;
        config.document.assets_dirs = Some(vec!["assets".to_string()]);
        store.write_config(&config).unwrap();
        for dir in ["assets/sub", "old"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in [
            "assets/a.png",
            "assets/sub/b.png",
            "old/c.png",
            "old/beside.png",
            "d.png",
            "beside.png",
            "old/changed.png",
            "old/lost.png",
        ] {
            fs::write(root.join(file), file).unwrap();
        }
        let recorded = [
            "assets//sub/b.png",
            "old/./c.png",
            "d.png",
            "old/changed.png",
            "old/lost.png",
            ".verso.readme/config.toml",
            "link.png",
            "outside.png",
        ];
        #[cfg(unix)]
        for (link, target) in [
            ("link.png", root.join(".verso.readme/config.toml")),
            ("outside.png", PathBuf::from("/etc/hosts")),
        ] {
            std::os::unix::fs::symlink(target, root.join(link)).unwrap();
        }
        let content_hash = canon::content_hash("# Readme\n");
        store.store_object(&content_hash, b"# Readme\n").unwrap();
        let mut assets = recorded
            .map(|path| {
                // The last commit had other contents. Only one still has the blob.
                let bytes = match path {
                    "old/changed.png" | "old/lost.png" => path.replace("old/", "was ").into_bytes(),
                    _ => fs::read(root.join(path)).unwrap_or_default(),
                };
                let (hash, size) = objects::compute_asset_hash(&bytes);
                if path == "old/changed.png" {
                    store.store_asset_blob(&hash, &bytes).unwrap();
                }
                objects::AssetEntry {
                    path: path.to_string(),
                    hash,
                    size,
                }
            })
            .to_vec();
        assets.sort_by(|a, b| a.path.cmp(&b.path));
        let head = Revision {
            rev_id: Revision::compute_id(&[], "test", None, &content_hash, &assets),
            parents: vec![],
            contributor: "test".to_string(),
            message: None,
            content_hash,
            assets,
            created_at: "2025-01-02T00:00:00.000Z".to_string(),
            session: None,
        };
        store.store_revision(&head).unwrap();
        store.write_head(&head.rev_id).unwrap();

        let single = build_router(DocRegistry::single(Arc::new(store)));
        let state = DocRegistry::workspace(discover_workspace(&root).unwrap(), &root);
        let page = state.default_doc().unwrap().page_path();
        let workspace = build_router(state);
        let get = |router: &Router, uri: String| {
            let request = Request::get(uri).body(axum::body::Body::empty()).unwrap();
            let response = router.clone().oneshot(request);
            async move {
                let (parts, body) = response.await.unwrap().into_parts();
                (parts.status, to_bytes(body, usize::MAX).await.unwrap())
            }
        };
        for (path, file) in [
            ("assets//a.png", Some("assets/a.png")),
            ("assets/%2Fa.png", Some("assets/a.png")),
            ("assets//sub/b.png", Some("assets/sub/b.png")),
            ("old/c.png", Some("old/c.png")),
            ("d.png", Some("d.png")),
            ("%2Fd.png", Some("d.png")),
            ("beside.png", None),
            ("old/beside.png", None),
            // What HEAD records, and not what the user has there now.
            ("old/changed.png", Some("was changed.png")),
            ("old/lost.png", None),
            (".verso.readme/config.toml", None),
            ("link.png", None),
            ("outside.png", None),
            ("%2Fetc/hosts", None),
        ] {
            for uri in [format!("{page}/{path}"), format!("/d/{path}")] {
                let (status, body) = get(&workspace, uri.clone()).await;
                let expected = match file {
                    Some(file) => (StatusCode::OK, file.as_bytes()),
                    None => (StatusCode::NOT_FOUND, &[][..]),
                };
                assert_eq!((status, &body[..]), expected, "{uri}");
            }
        }
        for uri in ["/assets//a.png", "/assets/%2Fa.png"] {
            let (status, body) = get(&single, uri.to_string()).await;
            assert_eq!((status, &body[..]), (StatusCode::OK, &b"assets/a.png"[..]));
        }
        // Not even from an assets directory.
        fs::create_dir(root.join("assets/.Verso.old")).unwrap();
        fs::write(root.join("assets/.Verso.old/HEAD"), "x").unwrap();
        let (status, _) = get(&single, "/assets/.Verso.old/HEAD".to_string()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_writes_by_local_id_go_to_the_named_doc() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let (a, b) = (root.join("a"), root.join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        init_doc_with_revision(&a, "# A\n", "alice");
        let b_head = init_doc_with_revision(&b, "# B\n", "bob");

        let state = DocRegistry::new(discover_workspace(&root).unwrap(), ServeScope::Workspace);
        assert_eq!(
            state.default_doc().unwrap().store.root,
            a,
            "a/document is the default"
        );
        let b = doc_at(&state, "b/document");
        let (b_api, b_store) = (format!("{}/api", b.page_path()), &b.store);
        let router = build_router(state.clone());
        let post = |uri: &str, body: serde_json::Value| {
            let req = Request::post(uri)
                .header("Content-Type", "application/json")
                .header("X-Contributor-Name", "Rev")
                .header("X-Contributor-Email", "rev@x")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap();
            router.clone().oneshot(req)
        };

        // Save
        let resp = post(
            &format!("{b_api}/doc"),
            serde_json::json!({"content": "# B\n\nEdited.\n", "base_rev": b_head}),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(b_store.read_working_copy().unwrap(), "# B\n\nEdited.\n");
        assert_eq!(
            state
                .default_doc()
                .unwrap()
                .store
                .read_working_copy()
                .unwrap(),
            "# A\n"
        );

        // Comment, then resolve it
        let resp = post(
            &format!("{b_api}/comments"),
            serde_json::json!({"body": "on b"}),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let comment: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let id = comment["id"].as_str().unwrap();
        assert_eq!(b_store.read_comments().unwrap().len(), 1);
        assert!(state
            .default_doc()
            .unwrap()
            .store
            .read_comments()
            .unwrap()
            .is_empty());
        let resp = post(
            &format!("{b_api}/comments/{id}/resolve"),
            serde_json::json!({}),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Contributors
        let resp = router
            .clone()
            .oneshot(
                Request::get(format!("{b_api}/contributors"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let names = String::from_utf8_lossy(&body).to_string();
        assert!(names.contains("Rev"), "{names}");
        let default_names = serde_json::to_string(
            &state
                .default_doc()
                .unwrap()
                .store
                .read_contributors()
                .unwrap(),
        )
        .unwrap();
        assert!(!default_names.contains("Rev"), "{default_names}");

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_anchor_that_would_not_read_back_is_refused() {
        use axum::http::Request;
        use tower::ServiceExt;
        use verso_core::record_json::RESERVED_KEY;

        let root = tmp_dir();
        init_named_doc(&root, "demo", "# Demo\n");
        let state = DocRegistry::new(discover_folder(&root).unwrap(), ServeScope::Folder);
        let doc = doc_at(&state, "demo");
        let api = format!("{}/api", doc.page_path());
        let router = build_router(state);
        // Written out, since serializing a `Value` would sort the key first.
        let reserved = format!(r#""{RESERVED_KEY}":"nope""#);
        // The record and its anchor are two levels, so 99 more is one too many.
        let deep = format!(r#""x":{}{}"#, "[".repeat(99), "]".repeat(99));
        for (path, text, extra, problem) in [
            ("comments", "body", &reserved, RESERVED_KEY),
            ("suggestions", "replacement", &reserved, RESERVED_KEY),
            ("comments", "body", &deep, "levels deep"),
            ("suggestions", "replacement", &deep, "levels deep"),
        ] {
            let anchor = format!(
                r#"{{"rev":"r","start":0,"end":1,"exact":"x","prefix":"","suffix":"",{extra}}}"#
            );
            let body = format!(r#"{{"{text}":"hi","anchor":{anchor}}}"#);
            let req = Request::post(format!("{api}/{path}"))
                .header("Content-Type", "application/json")
                .body(axum::body::Body::from(body))
                .unwrap();
            let resp = router.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{path}");
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(String::from_utf8_lossy(&bytes).contains(problem));
        }
        assert!(doc.store.read_comments().unwrap().is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_push_by_local_id_uses_the_named_doc() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_named_doc(&root, "demo", "# Demo\n");
        init_named_doc(&root, "spec", "# Spec\n");
        let state = DocRegistry::new(discover_folder(&root).unwrap(), ServeScope::Folder);
        let uri = format!("{}/api/push", doc_at(&state, "spec").page_path());
        let router = build_router(state);
        // Neither has a remote: the share command names the document asked for.
        let resp = router
            .oneshot(Request::post(uri).body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let command = v["command"].as_str().unwrap();
        assert!(command.contains("spec.md"), "{command}");
        assert!(!command.contains("demo.md"), "{command}");
        fs::remove_dir_all(&root).unwrap();
    }

    /// What `/d/...` answers: the page and the document behind it, old
    /// path URLs, and a document's relative links.
    #[tokio::test]
    async fn test_doc_pages_by_local_id() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_named_doc(&root, "readme", "# Readme\n");
        let designs = root.join("designs");
        fs::create_dir_all(designs.join("assets")).unwrap();
        init_named_doc(&designs, "auth", "# Auth\n");
        init_named_doc(&designs, "spec.v2", "# Spec\n");
        fs::write(designs.join("assets/flow.svg"), b"<svg/>").unwrap();

        let state = DocRegistry::new(discover_workspace(&root).unwrap(), ServeScope::Workspace);
        let page = |path: &str| doc_at(&state, path).page_path();
        let (auth, spec, readme) = (
            page("designs/auth"),
            page("designs/spec.v2"),
            page("readme"),
        );
        let router = build_router(state);
        let get = |uri: &str, accept: &str| {
            let router = router.clone();
            let req = Request::get(uri)
                .header("Accept", accept)
                .header("Host", "localhost:3773")
                .body(axum::body::Body::empty())
                .unwrap();
            async move {
                let resp = router.oneshot(req).await.unwrap();
                let status = resp.status();
                let header = |name| {
                    let value = resp.headers().get(name);
                    value.map_or("", |v| v.to_str().unwrap()).to_string()
                };
                let (ct, location) = (header(header::CONTENT_TYPE), header(header::LOCATION));
                let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
                let body = String::from_utf8_lossy(&body).to_string();
                (status, ct, location, body)
            }
        };

        // A browser gets the app; others get the document, as on vso.pub.
        let (status, ct, _, _) = get(&auth, "text/html").await;
        assert_eq!(status, StatusCode::OK);
        assert!(ct.starts_with("text/html"), "{ct}");
        let (_, _, _, body) = get(&auth, "text/markdown").await;
        assert_eq!(body, "# Auth\n");
        let (_, _, _, body) = get(&auth, "*/*").await;
        assert!(
            body.contains(&format!("GET http://localhost:3773{auth}/api/comments")),
            "the hint names this document's own API: {body}"
        );
        let (_, _, _, body) = get(&auth, "application/json").await;
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(format!("/d/{}", json["local_id"].as_str().unwrap()), auth);

        // URLs from before local IDs, and links to other documents, redirect.
        // (`../readme.md` on an auth page reaches the server as `/d/readme.md`.)
        for (uri, target) in [
            ("/d/designs/auth".to_string(), &auth),
            ("/d/designs/auth/".to_string(), &auth),
            ("/d/readme".to_string(), &readme),
            ("/d/readme.md".to_string(), &readme),
            (format!("{auth}/spec.v2"), &spec),
            (format!("{auth}/spec.v2.md"), &spec),
            (format!("{auth}/spec.v2/"), &spec),
            (format!("{readme}/designs/auth.md"), &auth),
        ] {
            let (status, _, location, _) = get(&uri, "text/html").await;
            assert!(status.is_redirection(), "{uri}: {status}");
            assert_eq!(&location, target, "{uri}");
            // A link to one revision mustn't become one to the latest (protocol §3.5).
            let (_, _, location, _) = get(&format!("{uri}?rev=0123abcd"), "text/html").await;
            assert_eq!(location, format!("{target}?rev=0123abcd"), "{uri}");
        }

        // A file link resolves against the document's directory.
        let (status, ct, _, body) = get(&format!("{auth}/assets/flow.svg"), "image/*").await;
        assert_eq!((status, ct.as_str()), (StatusCode::OK, "image/svg+xml"));
        assert_eq!(body, "<svg/>");
        let (status, ..) = get(&format!("{readme}/assets/flow.svg"), "image/*").await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // A trailing slash is the same page.
        let (_, _, _, body) = get(&format!("{auth}/"), "text/markdown").await;
        assert_eq!(body, "# Auth\n");

        // Unknown: the app's not-found page for a browser, else a 404.
        for uri in ["/d/nope".to_string(), format!("{auth}/nope")] {
            let (status, ct, _, _) = get(&uri, "text/html").await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert!(ct.starts_with("text/html"), "{uri}: {ct}");
            let (status, ..) = get(&uri, "*/*").await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        }

        fs::remove_dir_all(&root).unwrap();
    }

    /// `?rev=` at every address that answers with Markdown or JSON.
    #[tokio::test]
    async fn test_addresses_honor_rev() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let first = init_doc_with_revision(&root, "# First\n", "a <a@x>");
        let store = Store::open_for_file(&root.join("document.md")).unwrap();
        // Two more. The messages, found by trying, give IDs with the same first 8
        // characters.
        let commit = |message: &str, content: &str| {
            let content_hash = canon::content_hash(content);
            store
                .store_object(&content_hash, content.as_bytes())
                .unwrap();
            let rev = Revision {
                rev_id: Revision::compute_id(&[], "test", Some(message), &content_hash, &[]),
                parents: vec![],
                contributor: "test".to_string(),
                message: Some(message.to_string()),
                content_hash,
                assets: vec![],
                created_at: "2025-01-02T00:00:00.000Z".to_string(),
                session: None,
            };
            store.store_revision(&rev).unwrap();
            rev.rev_id
        };
        let other = commit("278024", "# Other\n");
        let head = commit("12612", "# Head\n");
        assert_eq!(other[..8], head[..8]);
        store.write_head(&head).unwrap();
        store.overwrite_working_copy("# Uncommitted\n").unwrap();

        let folder = DocRegistry::new(discover_folder(&root).unwrap(), ServeScope::Folder);
        let page = folder.default_doc().unwrap().page_path();
        let router = build_router(folder);
        let get = |uri: String, accept: &'static str| {
            let router = router.clone();
            async move {
                let req = Request::get(&uri)
                    .header("Accept", accept)
                    .header("Host", "localhost:3773")
                    .body(axum::body::Body::empty())
                    .unwrap();
                let resp = router.oneshot(req).await.unwrap();
                let (parts, body) = resp.into_parts();
                let body = to_bytes(body, usize::MAX).await.unwrap();
                let body = String::from_utf8_lossy(&body).to_string();
                (parts.status, parts.headers, body)
            }
        };

        for address in ["/".to_string(), page.clone(), format!("{page}/")] {
            for (rev, id, text) in [
                (first.as_str(), &first, "# First\n"),
                (&first[..8], &first, "# First\n"),
                (&other, &other, "# Other\n"),
                (&other[..9], &other, "# Other\n"),
                // HEAD's own text, without the uncommitted edit
                (&head, &head, "# Head\n"),
            ] {
                let uri = format!("{address}?x=1&rev={rev}");
                let (status, headers, body) = get(uri.clone(), "text/markdown").await;
                assert_eq!((status, body.as_str()), (StatusCode::OK, text), "{uri}");
                assert_eq!(headers[REVISION_HEADER], id.as_str(), "{uri}");
                assert_eq!(headers[header::VARY], "Accept");

                let (status, headers, body) = get(uri.clone(), "*/*").await;
                assert_eq!(status, StatusCode::OK, "{uri}");
                assert_eq!(headers[REVISION_HEADER], id.as_str(), "{uri}");
                assert!(body.ends_with(&format!("-->\n\n{text}")), "{uri}: {body}");
                assert!(body.contains(&format!("/api/revisions/{id}\n")), "{body}");
                assert!(!body.contains("/api/comments"), "{body}");
                assert!(!body.contains("Current head"), "{body}");

                let (status, headers, body) = get(uri.clone(), "application/json").await;
                assert_eq!(status, StatusCode::OK, "{uri}");
                assert_eq!(headers[REVISION_HEADER], id.as_str(), "{uri}");
                let json: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(json["rev_id"], id.as_str());
                assert_eq!(json["content"], text);
                assert_eq!(json["title"], text[2..].trim());
                assert_eq!(json["filename"], "document.md");
                assert_eq!(format!("/d/{}", json["local_id"].as_str().unwrap()), page);
                assert!(json.get("head").is_none() && json.get("author").is_none());
            }

            let hash = canon::content_hash("# First\n");
            for (query, expected) in [
                (format!("rev={}", "f".repeat(64)), StatusCode::NOT_FOUND),
                ("rev=ffffffff".to_string(), StatusCode::NOT_FOUND),
                // A content blob isn't a revision.
                (format!("rev={hash}"), StatusCode::NOT_FOUND),
                (format!("rev={}", &head[..8]), StatusCode::BAD_REQUEST),
                (format!("rev={}", &first[..7]), StatusCode::BAD_REQUEST),
                (format!("rev={first}0"), StatusCode::BAD_REQUEST),
                ("rev=ABCDEF0123".to_string(), StatusCode::BAD_REQUEST),
                ("rev=../../HEAD".to_string(), StatusCode::BAD_REQUEST),
                ("rev=".to_string(), StatusCode::BAD_REQUEST),
                ("rev".to_string(), StatusCode::BAD_REQUEST),
                ("%72ev=".to_string(), StatusCode::BAD_REQUEST),
                (format!("rev={first}&rev={first}"), StatusCode::BAD_REQUEST),
            ] {
                for accept in ["text/markdown", "*/*", "application/json"] {
                    let uri = format!("{address}?{query}");
                    let (status, headers, body) = get(uri.clone(), accept).await;
                    assert_eq!(status, expected, "{uri}: {body}");
                    assert_eq!(headers[header::VARY], "Accept");
                    assert!(headers.get(REVISION_HEADER).is_none());
                    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
                    assert!(json["error"].is_string(), "{uri}: {body}");
                }
            }

            // Without `rev`: the working copy, as ever.
            let (_, headers, body) = get(format!("{address}?x=1"), "text/markdown").await;
            assert_eq!(body, "# Uncommitted\n");
            assert!(headers.get(REVISION_HEADER).is_none());
            let (_, _, body) = get(address.clone(), "application/json").await;
            let json: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(json["head"], head.as_str());
            assert!(json.get("rev_id").is_none());
        }

        let (_, _, body) = get(format!("/index.md?rev={first}"), "text/html").await;
        assert!(body.ends_with("-->\n\n# First\n"), "{body}");
        // `/` would give this client the web page.
        let latest = "GET http://localhost:3773/index.md\n";
        assert!(body.contains(latest), "{body}");
        let (_, _, body) = get(format!("/?rev={first}"), "*/*").await;
        assert!(body.contains("GET http://localhost:3773\n"), "{body}");
        let (status, ..) = get("/index.md?rev=nope".to_string(), "text/html").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // By path: a redirect that keeps `rev`, and nothing else.
        for uri in ["/d/document", "/d/document.md", &format!("{page}/document")] {
            for (query, kept) in [
                (format!("?x=1&rev={first}&y"), format!("?rev={first}")),
                ("?rev=".to_string(), "?rev=".to_string()),
                ("?rev=a&%72ev=b".to_string(), "?rev=a&%72ev=b".to_string()),
                ("?x=1".to_string(), String::new()),
                (String::new(), String::new()),
            ] {
                let (status, headers, _) = get(format!("{uri}{query}"), "*/*").await;
                assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
                assert_eq!(headers[header::LOCATION], format!("{page}{kept}"));
            }
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// A document in another's assets directory is served as a file, which has
    /// the latest text. With `?rev=` that would be the wrong text.
    #[tokio::test]
    async fn test_rev_of_document_in_assets_dir_redirects() {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_named_doc(&root, "readme", "# Readme\n");
        fs::create_dir_all(root.join("assets")).unwrap();
        init_named_doc(&root.join("assets"), "spec", "# Spec\n");
        fs::write(root.join("assets/a.svg"), "<svg/>").unwrap();
        let state = DocRegistry::new(discover_workspace(&root).unwrap(), ServeScope::Workspace);
        let readme = doc_at(&state, "readme").page_path();
        let spec = doc_at(&state, "assets/spec").page_path();
        let router = build_router(state);
        let get = |uri: String| {
            let req = Request::get(uri).body(axum::body::Body::empty()).unwrap();
            router.clone().oneshot(req)
        };
        let resp = get(format!("{readme}/assets/spec.md?rev=0123456789"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            resp.headers()[header::LOCATION],
            format!("{spec}?rev=0123456789")
        );
        // A file that isn't a document has no other revision to give.
        for (file, status) in [
            ("spec.md", StatusCode::OK),
            ("a.svg", StatusCode::OK),
            ("a.svg?rev=0123456789", StatusCode::NOT_FOUND),
        ] {
            let resp = get(format!("{readme}/assets/{file}")).await.unwrap();
            assert_eq!(resp.status(), status, "{file}");
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// A lone document is reachable by its ID, WebSocket included, and by no other.
    #[tokio::test]
    async fn test_single_document_is_served_by_local_id() {
        let root = tmp_dir();
        init_named_doc(&root, "demo", "# Demo\n");
        let state = DocRegistry::new(discover_folder(&root).unwrap(), ServeScope::Single);
        let page = state.default_doc().unwrap().page_path();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = build_router(state.clone());
        tokio::spawn(async move { axum::serve(listener, router).await });

        let handshake = |path: String| async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
            let req = format!(
                "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
                 Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
            );
            sock.write_all(req.as_bytes()).await.unwrap();
            let mut buf = [0u8; 12];
            sock.read_exact(&mut buf).await.unwrap();
            String::from_utf8_lossy(&buf).to_string()
        };
        // An unknown ID is never answered with the one document being served.
        for uri in ["/d/nope", "/d/nope/", "/d/nope/x.png"] {
            use tower::ServiceExt;
            let req = axum::http::Request::get(uri)
                .header("Accept", "text/markdown")
                .body(axum::body::Body::empty())
                .unwrap();
            let resp = build_router(state.clone()).oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
        }
        assert_eq!(handshake(format!("{page}/api/ws")).await, "HTTP/1.1 101");
        assert_eq!(handshake("/api/ws".to_string()).await, "HTTP/1.1 101");
        assert_eq!(
            handshake("/d/nope/api/ws".to_string()).await,
            "HTTP/1.1 404"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_suggestions_by_local_id_use_the_named_doc() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let default_dir = root.join("designs");
        let nested_dir = root.join("notes");
        fs::create_dir_all(&default_dir).unwrap();
        fs::create_dir_all(&nested_dir).unwrap();
        init_doc_with_revision(&default_dir, "# Other\n", "a <a@x>");
        let spec_head = init_doc_with_revision(&nested_dir, "# Spec draft\n", "b <b@x>");

        let docs = discover_workspace(&root).unwrap();
        let state = DocRegistry::new(docs, ServeScope::Workspace);
        // "designs/document" sorts first, so it is the default. Suggest on the
        // other one.
        let (other, spec) = (
            state.default_doc().unwrap().clone(),
            doc_at(&state, "notes/document"),
        );
        let (other_store, spec_store) = (&other.store, &spec.store);
        let (other_api, spec_api) = [&other, &spec]
            .map(|d| format!("{}/api", d.page_path()))
            .into();
        let (mut other_rx, mut rx) = (other.tx.subscribe(), spec.tx.subscribe());
        let router = build_router(state);
        let send = |req: Request<axum::body::Body>| {
            let router = router.clone();
            async move {
                let resp = router.oneshot(req).await.unwrap();
                let status = resp.status();
                let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
                let json: serde_json::Value =
                    serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                (status, json)
            }
        };
        let post_suggestion = |exact: &str, start: usize, replacement: &str| {
            let body = serde_json::json!({
                "replacement": replacement,
                "anchor": {
                    "rev": spec_head,
                    "start": start,
                    "end": start + exact.len(),
                    "exact": exact,
                    "prefix": "",
                    "suffix": "",
                },
            });
            Request::post(format!("{spec_api}/suggestions"))
                .header("Content-Type", "application/json")
                .header("X-Contributor-Name", "Rev")
                .header("X-Contributor-Email", "rev@x")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap()
        };
        let get = |uri: &str| Request::get(uri).body(axum::body::Body::empty()).unwrap();
        let post = |uri: String| Request::post(uri).body(axum::body::Body::empty()).unwrap();

        // Create two suggestions on the non-default document.
        let (status, first) = send(post_suggestion("Spec", 2, "Design")).await;
        assert_eq!(status, StatusCode::CREATED, "{first}");
        let (status, second) = send(post_suggestion("draft", 7, "final")).await;
        assert_eq!(status, StatusCode::CREATED, "{second}");

        // Its own clients hear about them, and only they do.
        for _ in 0..2 {
            let msg: serde_json::Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
            assert_eq!(msg["type"], "suggestion");
        }
        assert!(other_rx.try_recv().is_err());

        // The workspace list names each document's ID and marks the default one.
        let (_, entries) = send(get("/api/workspace")).await;
        let defaults: Vec<_> = entries
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["path"].as_str().unwrap(),
                    e["local_id"].as_str().unwrap(),
                    e["default"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            defaults,
            [
                ("designs/document", other.local_id.as_str(), true),
                ("notes/document", spec.local_id.as_str(), false),
            ]
        );

        // They are listed for that document only.
        let (status, listed) = send(get(&format!("{spec_api}/suggestions"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed.as_array().unwrap().len(), 2);
        let (_, listed) = send(get("/api/suggestions")).await;
        assert_eq!(listed.as_array().unwrap().len(), 0);
        let (_, listed) = send(get(&format!("{other_api}/suggestions"))).await;
        assert_eq!(listed.as_array().unwrap().len(), 0);

        // The default document's routes can't accept or reject them.
        let id1 = first["id"].as_str().unwrap();
        let id2 = second["id"].as_str().unwrap();
        let (status, _) = send(post(format!("/api/suggestions/{id1}/accept"))).await;
        assert!(!status.is_success(), "got {status}");
        let (status, _) = send(post(format!("/api/suggestions/{id2}/reject"))).await;
        assert!(!status.is_success(), "got {status}");

        // Accepting edits that document and leaves the other alone.
        let (status, accepted) = send(post(format!("{spec_api}/suggestions/{id1}/accept"))).await;
        assert_eq!(status, StatusCode::OK, "{accepted}");
        assert_eq!(accepted["status"], "accepted");
        assert_eq!(spec_store.read_working_copy().unwrap(), "# Design draft\n");
        assert_eq!(other_store.read_working_copy().unwrap(), "# Other\n");

        let (status, rejected) = send(post(format!("{spec_api}/suggestions/{id2}/reject"))).await;
        assert_eq!(status, StatusCode::OK, "{rejected}");
        assert_eq!(rejected["status"], "rejected");

        // Its clients get the new text; the other document's hear nothing.
        let mut doc_msg = None;
        while let Ok(raw) = rx.try_recv() {
            let msg: serde_json::Value = serde_json::from_str(&raw).unwrap();
            if msg["type"] == "doc" {
                doc_msg = Some(msg);
            }
        }
        assert_eq!(doc_msg.unwrap()["content"], "# Design draft\n");
        assert!(other_rx.try_recv().is_err());

        // An unknown ID is a 404 on every method, whatever the body.
        let (status, body) = send(get("/d/nope/api/suggestions")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "document not found");
        for uri in [
            "/d/nope/api/suggestions".to_string(),
            format!("/d/nope/api/suggestions/{id1}/accept"),
            format!("/d/nope/api/suggestions/{id1}/reject"),
        ] {
            let (status, _) = send(post(uri)).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
        assert_eq!(spec_store.read_comments().unwrap().len(), 2);

        fs::remove_dir_all(&root).unwrap();
    }

    /// `/api/...` and `/d/<local_id>/api/...` are the same document for the
    /// default one, so a client at either URL hears a write made at the other.
    #[tokio::test]
    async fn test_default_doc_is_also_served_by_local_id() {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let default_dir = root.join("notes");
        fs::create_dir_all(&default_dir).unwrap();
        let head = init_doc_with_revision(&default_dir, "# Notes\n", "a <a@x>");

        let docs = discover_workspace(&root).unwrap();
        let state = DocRegistry::new(docs, ServeScope::Workspace);
        let mut rx = state.default_doc().unwrap().tx.subscribe();
        let uri = format!(
            "{}/api/suggestions",
            state.default_doc().unwrap().page_path()
        );
        let body = serde_json::json!({
            "replacement": "Memo",
            "anchor": {"rev": head, "start": 2, "end": 7, "exact": "Notes", "prefix": "", "suffix": ""},
        });
        let resp = build_router(state)
            .oneshot(
                Request::post(uri)
                    .header("Content-Type", "application/json")
                    .header("X-Contributor-Name", "Rev")
                    .header("X-Contributor-Email", "rev@x")
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let msg: serde_json::Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
        assert_eq!(msg["type"], "suggestion");

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_get_revision_by_local_id_resolves_that_doc() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let default_dir = root.join("designs");
        let nested_dir = root.join("notes");
        fs::create_dir_all(&default_dir).unwrap();
        fs::create_dir_all(&nested_dir).unwrap();
        init_doc_with_revision(&default_dir, "# Notes\n", "a <a@x>");
        let rev_id = init_doc_with_revision(&nested_dir, "# Spec\n", "b <b@x>");

        let docs = discover_workspace(&root).unwrap();
        let state = DocRegistry::new(docs, ServeScope::Workspace);
        let api = format!("{}/api", doc_at(&state, "notes/document").page_path());
        let router = build_router(state);
        let get = |uri: String| {
            let router = router.clone();
            async move {
                router
                    .oneshot(Request::get(uri).body(axum::body::Body::empty()).unwrap())
                    .await
                    .unwrap()
            }
        };

        // Full ID and a short prefix both resolve against the named document.
        for id in [rev_id.as_str(), &rev_id[..12]] {
            let resp = get(format!("{api}/revisions/{id}")).await;
            assert_eq!(resp.status(), StatusCode::OK);
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["rev_id"], rev_id);
            assert_eq!(json["content"], "# Spec\n");
        }

        // The single-document route only sees the default document.
        let resp = get(format!("/api/revisions/{}", &rev_id[..12])).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let resp = get(format!("/api/revisions/{}", rev_id)).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // Unknown document and unknown revision.
        let resp = get(format!("/d/nope/api/revisions/{rev_id}")).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let resp = get(format!("{api}/revisions/{}", "f".repeat(64))).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // A content blob in objects/ is not a revision, by full hash or prefix.
        let content_hash = canon::content_hash(&canon::canonicalize("# Spec\n"));
        for id in [content_hash.as_str(), &content_hash[..12]] {
            let resp = get(format!("{api}/revisions/{id}")).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        }

        // The revision ID must be hex, so it can't name a path outside objects/.
        let escape = format!("..%2F..%2F{}", "a".repeat(58));
        let resp = get(format!("{api}/revisions/{escape}")).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = get(format!("/api/revisions/{}", escape)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = get("/api/revisions/abc".to_string()).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_router_builds_without_panic() {
        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);

        // This will panic if any route pattern is invalid (e.g. catch-all not at end)
        let _router = build_router(state);

        fs::remove_dir_all(&root).unwrap();
    }

    // -----------------------------------------------------------------------
    // find_anchor_in_content unit tests
    // -----------------------------------------------------------------------

    fn anchor(exact: &str, prefix: &str, suffix: &str) -> Anchor {
        Anchor {
            rev: String::new(),
            start: 0,
            end: 0,
            exact: exact.to_string(),
            prefix: prefix.to_string(),
            suffix: suffix.to_string(),
        }
    }

    #[test]
    fn test_find_anchor_unambiguous() {
        let content = "Hello world, this is a test.";
        let a = anchor("world", "", "");
        assert_eq!(
            verso_core::reanchor::find_anchor_in_content(content, &a),
            Some((6, 11))
        );
    }

    #[test]
    fn test_find_anchor_with_prefix_suffix() {
        let content = "foo bar baz foo qux";
        // "foo" appears twice; the one preceded by "baz " and followed by " qux"
        let a = anchor("foo", "baz ", " qux");
        assert_eq!(
            verso_core::reanchor::find_anchor_in_content(content, &a),
            Some((12, 15))
        );
    }

    #[test]
    fn test_find_anchor_takes_the_nearest_of_several_matches() {
        let content = "é foo foo\n\nfoo\n";
        for (start, found) in [(0, 3), (2, 3), (6, 7), (8, 7), (11, 12), (99, 12)] {
            let a = Anchor {
                start,
                ..anchor("foo", "", "")
            };
            assert_eq!(
                verso_core::reanchor::find_anchor_in_content(content, &a),
                Some((found, found + 3)),
                "{start}"
            );
        }
    }

    #[test]
    fn test_locate_anchored_text_needs_the_same_text_after_edits() {
        use verso_core::reanchor::{locate_anchored_text, UnsureAnchor};
        let locate =
            |text: &str, a: &Anchor| locate_anchored_text(text, text, Some("Fox\n\nCat\n"), a);
        // A whole block has no context to compare.
        let a = anchor("Fox", "", "");
        assert_eq!(
            locate("The Fox ran.\n\nCat\n", &a),
            Err(UnsureAnchor::Edited)
        );
        assert_eq!(locate("New.\n\nFox\n\nCat\n", &a), Ok(Some(6..9)));
        assert_eq!(locate("Cat\n", &a), Ok(None));
    }

    #[test]
    fn test_find_anchor_no_match_returns_none() {
        let content = "Hello world.";
        let a = anchor("missing", "", "");
        assert_eq!(
            verso_core::reanchor::find_anchor_in_content(content, &a),
            None
        );
    }

    #[test]
    fn test_find_anchor_wrong_context_returns_none() {
        let content = "foo bar";
        // "foo" is present but not preceded by "xyz"
        let a = anchor("foo", "xyz ", "");
        assert_eq!(
            verso_core::reanchor::find_anchor_in_content(content, &a),
            None
        );
    }

    #[test]
    fn test_find_anchor_multibyte() {
        // "café" contains multi-byte UTF-8 characters
        let content = "Je bois du café le matin";
        let a = anchor("café", "du ", " le");
        let result = verso_core::reanchor::find_anchor_in_content(content, &a);
        assert!(result.is_some());
        let (start, end) = result.unwrap();
        assert_eq!(&content[start..end], "café");
    }

    #[test]
    fn test_find_anchor_empty_exact_returns_none() {
        let content = "some content";
        let a = anchor("", "", "");
        assert_eq!(
            verso_core::reanchor::find_anchor_in_content(content, &a),
            None
        );
    }

    // -----------------------------------------------------------------------
    // Suggestions endpoint integration tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_suggestions_list_empty() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::get("/api/suggestions")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json, serde_json::json!([]));

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_and_list_suggestion() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let body = serde_json::json!({
            "replacement": "new text",
            "anchor": {
                "rev": "abc123",
                "start": 0,
                "end": 5,
                "exact": "Hello",
                "prefix": "",
                "suffix": " World"
            }
        });

        let resp = router
            .clone()
            .oneshot(
                Request::post("/api/suggestions")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CREATED);
        let created: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(created["status"], "pending");
        assert_eq!(created["replacement"], "new text");

        // List should now return one suggestion
        let resp = router
            .oneshot(
                Request::get("/api/suggestions")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let list: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_accept_suggestion_creates_revision() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let initial_head = init_doc_with_revision(&root, "Hello World\n", "test-contributor");

        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();

        let suggestion_id = "aabbccdd11223344";
        let suggestion = serde_json::json!({
            "id": suggestion_id,
            "type": "suggestion",
            "contributor": "test-contributor",
            "contributor_name": "Test User",
            "contributor_email": "test@example.com",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": {"rev": initial_head, "start": 0, "end": 5, "exact": "Hello", "prefix": "", "suffix": " World"},
            "replacement": "Hi",
            "status": "pending",
            "applied_at": null,
            "applied_in_rev": null
        });
        store_raw
            .append_comment(&serde_json::to_string(&suggestion).unwrap())
            .unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store.clone());
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::post(format!("/api/suggestions/{}/accept", suggestion_id))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();

        assert_eq!(body["status"], "accepted");
        assert!(
            !body["applied_in_rev"].is_null(),
            "applied_in_rev must be set after accept"
        );

        // HEAD must have advanced beyond the initial fake rev
        let new_head = store.read_head().unwrap().expect("HEAD must be set");
        assert_ne!(new_head, initial_head, "HEAD must advance after accept");

        // Working copy must reflect the replacement
        let wc = store.read_working_copy().unwrap();
        assert!(
            wc.contains("Hi") && !wc.contains("Hello"),
            "working copy must contain replacement text"
        );

        // Revision object and content blob must both exist in the object store
        let new_rev_id = body["applied_in_rev"].as_str().unwrap();
        assert_eq!(new_rev_id, new_head);
        assert!(
            store.object_exists(new_rev_id),
            "revision object must be stored"
        );
        let expected_content_hash = canon::content_hash(&canon::canonicalize("Hi World\n"));
        assert!(
            store.object_exists(&expected_content_hash),
            "content blob must be stored under its content hash"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    /// A suggestion whose anchored text is edited before it is
    /// accepted used to be retargeted by fuzzy re-anchoring onto an approximate
    /// window of the edited text, so accepting it spliced the replacement over
    /// that window and left part of the edited sentence behind
    /// ("…of your own.!"). The edit must flag it STALE instead, and accepting
    /// it must be refused, leaving the document as edited.
    #[tokio::test]
    async fn test_accept_suggestion_refused_after_anchored_text_edited() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let sentence = "try leaving a comment or a suggestion of your own.";
        let original = format!("# Try it\n\nOpen this document, and\n{sentence}\n");
        let head = init_doc_with_revision(&root, &original, "test-contributor");
        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();

        let start = original.find(sentence).unwrap();
        let suggestion_id = "aabbccdd11223355";
        let suggestion = serde_json::json!({
            "id": suggestion_id,
            "type": "suggestion",
            "contributor": "test-contributor",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": {
                "rev": head, "start": start, "end": start + sentence.len(),
                "exact": sentence, "prefix": "Open this document, and\n", "suffix": ""
            },
            "replacement": "try leaving a short comment of your own.",
            "status": "pending",
            "applied_at": null,
            "applied_in_rev": null
        });
        store_raw
            .append_comment(&serde_json::to_string(&suggestion).unwrap())
            .unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store.clone());
        let router = build_router(state);

        let edited = original.replace("of your own.", "of your own!");
        let save = serde_json::json!({
            "content": edited, "base_rev": head,
            "author_name": "Editor", "author_email": "editor@example.com"
        });
        let resp = router
            .clone()
            .oneshot(
                Request::post("/api/doc")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(save.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(resp.status().is_success(), "save failed: {}", resp.status());

        let sug = store
            .read_comments()
            .unwrap()
            .into_iter()
            .find(|c| c["id"] == suggestion_id)
            .unwrap();
        assert_eq!(sug["status"], "pending");
        assert_eq!(sug["anchor_state"], "stale");
        assert_eq!(sug["anchor"]["exact"], sentence);

        let resp = router
            .oneshot(
                Request::post(format!("/api/suggestions/{}/accept", suggestion_id))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert!(body["error"].as_str().unwrap().contains("stale"), "{body}");
        assert_eq!(store.read_working_copy().unwrap(), edited);

        fs::remove_dir_all(&root).unwrap();
    }

    /// The same when the anchored text is still found, but in text that only
    /// contains it, or elsewhere.
    #[tokio::test]
    async fn test_accept_suggestion_refused_on_text_that_only_looks_the_same() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        for (text, exact, replacement, edited) in [
            ("Cost: $10\n", "10", "20", "Cost: $100\n"),
            ("Fox\n", "Fox", "Dog", "The Foxes ran.\n"),
            (
                "Total: 10 units.\n\nCost: 20 dollars.\n",
                "20",
                "25",
                "Total: 20 units.\n\nCost: 30 dollars.\n",
            ),
        ] {
            let root = tmp_dir();
            let head = init_doc_with_revision(&root, text, "test-contributor");
            let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
            let start = text.find(exact).unwrap();
            let anchor = verso_core::anchor::build_anchor(text, &head, start, start + exact.len());
            let suggestion = serde_json::json!({
                "id": "aabbccdd11223366",
                "type": "suggestion",
                "contributor": "test-contributor",
                "created_at": "2025-01-01T00:00:00.000Z",
                "last_modified": "2025-01-01T00:00:00.000Z",
                "anchor": anchor,
                "replacement": replacement,
                "status": "pending",
                "applied_at": null,
                "applied_in_rev": null
            });
            store.append_comment(&suggestion.to_string()).unwrap();
            let router = build_router(DocRegistry::single(store.clone()));

            let save = serde_json::json!({
                "content": edited, "base_rev": head,
                "author_name": "Editor", "author_email": "editor@example.com"
            });
            let save = Request::post("/api/doc")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(save.to_string()))
                .unwrap();
            let resp = router.clone().oneshot(save).await.unwrap();
            assert!(resp.status().is_success(), "save failed: {}", resp.status());

            let accept = Request::post("/api/suggestions/aabbccdd11223366/accept")
                .body(axum::body::Body::empty())
                .unwrap();
            let resp = router.oneshot(accept).await.unwrap();
            assert_eq!(resp.status(), StatusCode::CONFLICT, "{edited}");
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(body["error"].as_str().unwrap().contains("stale"), "{body}");
            assert_eq!(store.read_working_copy().unwrap(), edited);

            fs::remove_dir_all(&root).unwrap();
        }
    }

    /// A pending suggestion flagged STALE must not be accepted (spec §16.2).
    #[tokio::test]
    async fn test_accept_suggestion_refuses_stale_anchor() {
        assert_accept_refuses_detached_anchor("stale").await;
    }

    /// A pending suggestion flagged ORPHANED must not be accepted, even when its
    /// exact text and context still occur in the document (spec §16.2).
    #[tokio::test]
    async fn test_accept_suggestion_refuses_orphaned_anchor() {
        assert_accept_refuses_detached_anchor("orphaned").await;
    }

    /// A pending suggestion with an empty anchor (written by `suggest create`
    /// on a blank line, in older versions) is refused with 409 and a reason, not 500
    /// "could not locate anchor text"; the document is left alone.
    #[tokio::test]
    async fn test_accept_empty_anchor_suggestion_returns_409() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let head = init_doc_with_revision(&root, "# Title\n\nOld line.\n", "test-contributor");
        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();
        let suggestion = serde_json::json!({
            "id": "aabbccdd11223388",
            "type": "suggestion",
            "contributor": "test-contributor",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": {"rev": head, "start": 8, "end": 8, "exact": "", "prefix": "# Title\n", "suffix": "\nOld line.\n"},
            "replacement": "Inserted.",
            "status": "pending",
            "applied_at": null,
            "applied_in_rev": null
        });
        store_raw
            .append_comment(&serde_json::to_string(&suggestion).unwrap())
            .unwrap();
        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store.clone());

        let resp = build_router(state)
            .oneshot(
                Request::post("/api/suggestions/aabbccdd11223388/accept")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert!(
            body["error"].as_str().unwrap().contains("empty anchor"),
            "{body}"
        );
        assert_eq!(store.read_working_copy().unwrap(), "# Title\n\nOld line.\n");
        let sug = store
            .read_comments()
            .unwrap()
            .into_iter()
            .rfind(|v| v["id"] == "aabbccdd11223388")
            .unwrap();
        assert_eq!(sug["status"], "pending");

        fs::remove_dir_all(&root).unwrap();
    }

    /// Accepting or rejecting a suggestion that is no longer pending is 409
    /// naming its status, not 500; an unknown id is 404. Only its author can accept
    /// a rejected one, so for a request without an identity that is 403.
    #[tokio::test]
    async fn test_accept_or_reject_resolved_suggestion_returns_409() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        for (status, expected) in [
            ("accepted", "already accepted"),
            ("rejected", "already rejected"),
            ("not_applicable", "no longer applies"),
        ] {
            let root = tmp_dir();
            let head = init_doc_with_revision(&root, "Hello World\n", "test-contributor");
            let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();
            let suggestion = serde_json::json!({
                "id": "aabbccdd11223377",
                "type": "suggestion",
                "contributor": "test-contributor",
                "created_at": "2025-01-01T00:00:00.000Z",
                "last_modified": "2025-01-01T00:00:00.000Z",
                "anchor": {"rev": head, "start": 0, "end": 5, "exact": "Hello", "prefix": "", "suffix": " World"},
                "replacement": "Hi",
                "status": status,
                "applied_at": null,
                "applied_in_rev": null
            });
            store_raw
                .append_comment(&serde_json::to_string(&suggestion).unwrap())
                .unwrap();

            let store = Arc::new(store_raw);
            let state = DocRegistry::single(store.clone());
            let router = build_router(state);
            for action in ["accept", "reject"] {
                let resp = router
                    .clone()
                    .oneshot(
                        Request::post(format!("/api/suggestions/aabbccdd11223377/{action}"))
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let (code, expected) = match (action, status) {
                    ("accept", "rejected") => (StatusCode::FORBIDDEN, "only its author"),
                    _ => (StatusCode::CONFLICT, expected),
                };
                assert_eq!(resp.status(), code, "{action} {status}");
                let body: serde_json::Value =
                    serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap())
                        .unwrap();
                assert!(
                    body["error"].as_str().unwrap().contains(expected),
                    "{action} {status}: {body}"
                );

                let resp = router
                    .clone()
                    .oneshot(
                        Request::post(format!("/api/suggestions/0000000000000000/{action}"))
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{action}");
            }
            assert_eq!(store.read_working_copy().unwrap(), "Hello World\n");

            fs::remove_dir_all(&root).unwrap();
        }
    }

    async fn assert_accept_refuses_detached_anchor(anchor_state: &str) {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let head = init_doc_with_revision(&root, "Hello World\n", "test-contributor");
        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();
        let suggestion = serde_json::json!({
            "id": "aabbccdd11223366",
            "type": "suggestion",
            "contributor": "test-contributor",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": {"rev": head, "start": 0, "end": 5, "exact": "Hello", "prefix": "", "suffix": " World"},
            "anchor_state": anchor_state,
            "replacement": "Hi",
            "status": "pending",
            "applied_at": null,
            "applied_in_rev": null
        });
        store_raw
            .append_comment(&serde_json::to_string(&suggestion).unwrap())
            .unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store.clone());
        let resp = build_router(state)
            .oneshot(
                Request::post("/api/suggestions/aabbccdd11223366/accept")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert!(
            body["error"].as_str().unwrap().contains(anchor_state),
            "{body}"
        );
        assert_eq!(store.read_working_copy().unwrap(), "Hello World\n");

        fs::remove_dir_all(&root).unwrap();
    }

    /// Commit `content`, add pending suggestions built from
    /// `(id, exact, prefix, suffix, replacement)`, accept `accept_id`, and
    /// return the working copy and the stored records.
    async fn accept_in_serve(
        content: &str,
        suggestions: &[(&str, &str, &str, &str, &str)],
        accept_id: &str,
    ) -> (String, Vec<serde_json::Value>) {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let head = init_doc_with_revision(&root, content, "test-contributor");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        for (id, exact, prefix, suffix, replacement) in suggestions {
            let at = content.find(&format!("{prefix}{exact}{suffix}")).unwrap() + prefix.len();
            let start = content[..at].chars().count();
            let s = serde_json::json!({
                "id": id,
                "type": "suggestion",
                "contributor": "test-contributor",
                "created_at": "2025-01-01T00:00:00.000Z",
                "last_modified": "2025-01-01T00:00:00.000Z",
                "anchor": {"rev": head, "start": start, "end": start + exact.chars().count(),
                           "exact": exact, "prefix": prefix, "suffix": suffix},
                "replacement": replacement,
                "status": "pending",
                "applied_at": null,
                "applied_in_rev": null
            });
            store
                .append_comment(&serde_json::to_string(&s).unwrap())
                .unwrap();
        }
        let state = DocRegistry::single(store.clone());
        let resp = build_router(state)
            .oneshot(
                Request::post(format!("/api/suggestions/{}/accept", accept_id))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let result = (
            store.read_working_copy().unwrap(),
            store.read_comments().unwrap(),
        );
        fs::remove_dir_all(&root).unwrap();
        result
    }

    /// Suggestions made by token or quote, on one of several identical blocks and
    /// on several lines, replace the text they were made for.
    #[tokio::test]
    async fn test_accept_suggestion_made_by_token_or_quote() {
        use crate::ops::{self, AnchorTarget};
        use axum::http::Request;
        use tower::ServiceExt;

        const TEXT: &str = "Same.\n\nOne\ntwo.\n\nSame.\n";
        let tokens = verso_core::blocks::split(TEXT);
        let quote = |text: &str, occurrence| AnchorTarget::Quote {
            text: text.to_string(),
            occurrence,
        };
        for (target, expected) in [
            (
                AnchorTarget::Token(tokens[2].token.clone()),
                "Same.\n\nOne\ntwo.\n\nX\n",
            ),
            (quote("Same.", Some(2)), "Same.\n\nOne\ntwo.\n\nX\n"),
            (
                AnchorTarget::Token(tokens[1].token.clone()),
                "Same.\n\nX\n\nSame.\n",
            ),
            (quote("One two.", None), "Same.\n\nX\n\nSame.\n"),
        ] {
            let root = tmp_dir();
            init_doc_with_revision(&root, TEXT, "test-contributor");
            let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
            let mut config = store.read_config().unwrap();
            config.author = Some(verso_core::store::AuthorConfig {
                name: "Ann".to_string(),
                email: "ann@example.com".to_string(),
            });
            store.write_config(&config).unwrap();
            let made = ops::create_suggestion(&store, &target, "X", None, ops::Agent(None));
            let id = made.unwrap().value.id;
            let resp = build_router(DocRegistry::single(store.clone()))
                .oneshot(
                    Request::post(format!("/api/suggestions/{id}/accept"))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{target:?}");
            assert_eq!(store.read_working_copy().unwrap(), expected, "{target:?}");
            fs::remove_dir_all(&root).unwrap();
        }
    }

    /// A file edited outside of verso doesn't make a suggestion replace another
    /// copy of its text.
    #[tokio::test]
    async fn test_accept_never_picks_another_copy() {
        use axum::http::Request;
        use tower::ServiceExt;

        let lines = "1\n2\n3\n4\n5\n6\n7\n8\n9\n\n";
        let head_text = format!("{lines}Same.\n\nSame.\n");
        for (on_disk, expected) in [
            // The same text with other line endings.
            (
                head_text.replace('\n', "\r\n"),
                Some(format!("{lines}Same.\n\nX\n")),
            ),
            (format!("New.\n\n{head_text}"), None),
            (format!("{lines}Same.\n"), None),
        ] {
            let root = tmp_dir();
            let head = init_doc_with_revision(&root, &head_text, "test-contributor");
            let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
            let start = head_text.rfind("Same.").unwrap();
            let s = serde_json::json!({
                "id": "aabbccdd11223344", "type": "suggestion",
                "contributor": "test-contributor",
                "created_at": "2025-01-01T00:00:00.000Z",
                "last_modified": "2025-01-01T00:00:00.000Z",
                "anchor": {"rev": head, "start": start, "end": start + 5,
                           "exact": "Same.", "prefix": "", "suffix": ""},
                "replacement": "X", "status": "pending",
                "applied_at": null, "applied_in_rev": null
            });
            store.append_comment(&s.to_string()).unwrap();
            fs::write(root.join("document.md"), &on_disk).unwrap();
            let resp = build_router(DocRegistry::single(store.clone()))
                .oneshot(
                    Request::post("/api/suggestions/aabbccdd11223344/accept")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = match expected {
                Some(_) => StatusCode::OK,
                None => StatusCode::CONFLICT,
            };
            assert_eq!(resp.status(), status, "{on_disk:?}");
            let after = fs::read_to_string(root.join("document.md")).unwrap();
            assert_eq!(after, expected.unwrap_or(on_disk));
            fs::remove_dir_all(&root).unwrap();
        }
    }

    /// An anchor's `rev` comes from the client. Used as a path, it could name a
    /// file that is huge or, like this pipe, never ends.
    #[cfg(unix)]
    #[test]
    fn test_revision_text_opens_only_revision_ids() {
        use crate::ops::revision_text;
        let root = tmp_dir();
        let rev = init_doc_with_revision(&root, "Text.\n", "test-contributor");
        let store = Store::open_for_file(&root.join("document.md")).unwrap();
        assert_eq!(revision_text(&store, &rev).as_deref(), Some("Text.\n"));

        let pipe = root.canonicalize().unwrap().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || send.send(revision_text(&store, pipe.to_str().unwrap())));
        let text = receive.recv_timeout(std::time::Duration::from_secs(20));
        assert_eq!(text.expect("it opened the pipe"), None);
        fs::remove_dir_all(&root).unwrap();
    }

    /// A browser can post an anchor on a revision that is no longer HEAD.
    #[tokio::test]
    async fn test_accept_follows_an_anchor_on_an_older_revision() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        const SAME: (&str, usize, &str) = ("Same.", 7, "");
        const TEN: (&str, usize, &str) = ("10", 15, "Cost: $");
        let plan_b = "Plan B\n\nCost: $10\n";
        let both = format!("Plan A\n\nCost: $10\n\n{plan_b}");
        let two = "Intro\n\nSame.\n\nSame.\n";
        for (is_known, old, head, file, (exact, start, prefix), expected) in [
            // Its offsets fit the other copy in HEAD.
            (
                true,
                two,
                "Same.\n\nSame.\n",
                "Same.\n\nSame.\n",
                SAME,
                Err("more than once"),
            ),
            (
                false,
                two,
                "Same.\n\nSame.\n",
                "Same.\n\nSame.\n",
                SAME,
                Err("revision that isn't here"),
            ),
            // HEAD had a copy that is the only one left in the file.
            (
                true,
                plan_b,
                &both,
                "Plan A\n\nCost: $10\n",
                TEN,
                Err("more than once"),
            ),
            // Changed since HEAD.
            (
                true,
                plan_b,
                "New.\n\nPlan B\n\nCost: $10\n",
                "New.\n\nPlan B\n\nCost: $100\n",
                TEN,
                Err("; undo the changes to it, or reject"),
            ),
            // Changed in HEAD, so undoing the edit of the file doesn't help.
            (
                true,
                plan_b,
                "Plan B\n\nCost: $100\n",
                "Plan B\n\nCost: $100\n\nMore.\n",
                TEN,
                Err("may be other text; reject it and make it again"),
            ),
            // Removed in HEAD, and in the file again.
            (
                true,
                plan_b,
                "Plan B\n",
                plan_b,
                TEN,
                Err("not in the current revision; reject it and make it again"),
            ),
            // Removed from the file.
            (
                true,
                plan_b,
                "New.\n\nPlan B\n\nCost: $10\n",
                "New.\n\nPlan B\n",
                TEN,
                Err("no longer in the document; undo the changes to it, or reject"),
            ),
            // Kept, both in HEAD and in the file.
            (
                true,
                plan_b,
                "New.\n\nPlan B\n\nCost: $10\n",
                "Newer.\n\nPlan B\n\nCost: $10\n",
                TEN,
                Ok("Newer.\n\nPlan B\n\nCost: $X\n"),
            ),
        ] {
            let root = tmp_dir();
            let first = init_doc_with_revision(&root, old, "test-contributor");
            let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
            let mut config = store.read_config().unwrap();
            config.author = Some(verso_core::store::AuthorConfig {
                name: "Ann".to_string(),
                email: "ann@example.com".to_string(),
            });
            store.write_config(&config).unwrap();
            store.overwrite_working_copy(head).unwrap();
            crate::ops::commit(&store, None, crate::ops::Agent(None)).unwrap();
            store.overwrite_working_copy(file).unwrap();
            let rev = if is_known { first } else { "0".repeat(64) };
            let s = serde_json::json!({
                "id": "aabbccdd11223344", "type": "suggestion",
                "contributor": "test-contributor",
                "created_at": "2025-01-01T00:00:00.000Z",
                "last_modified": "2025-01-01T00:00:00.000Z",
                "anchor": {"rev": rev, "start": start, "end": start + exact.len(),
                           "exact": exact, "prefix": prefix, "suffix": ""},
                "replacement": "X", "status": "pending",
                "applied_at": null, "applied_in_rev": null
            });
            store.append_comment(&s.to_string()).unwrap();
            let resp = build_router(DocRegistry::single(store.clone()))
                .oneshot(
                    Request::post("/api/suggestions/aabbccdd11223344/accept")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status();
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let body = String::from_utf8(body.to_vec()).unwrap();
            let after = store.read_working_copy().unwrap();
            match expected {
                Ok(text) => {
                    assert_eq!(status, StatusCode::OK, "{body}");
                    assert_eq!(after, text);
                }
                Err(message) => {
                    assert_eq!(status, StatusCode::CONFLICT, "{file:?}");
                    assert!(body.contains(message), "{body}");
                    assert_eq!(after, file);
                }
            }
            fs::remove_dir_all(&root).unwrap();
        }
    }

    /// The editor makes anchors on the file as it is, naming HEAD.
    #[tokio::test]
    async fn test_accept_suggestion_with_offsets_in_the_file() {
        for (on_disk, exact, start, expected) in [
            // CRLF line endings, repeated text, and a selection of two lines.
            (
                "a\r\n\r\nSame.\r\n\r\nSame.\r\n",
                "Same.",
                14,
                "a\n\nSame.\n\nX\n",
            ),
            (
                "a\r\n\r\nSame.\r\n\r\nSame.\r\n",
                "Same.",
                5,
                "a\n\nX\n\nSame.\n",
            ),
            ("a\r\n\r\nb\r\nc\r\n", "b\r\nc", 5, "a\n\nX\n"),
        ] {
            let root = tmp_dir();
            let head =
                init_doc_with_revision(&root, &canon::canonicalize(on_disk), "test-contributor");
            fs::write(root.join("document.md"), on_disk).unwrap();
            let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
            let router = build_router(DocRegistry::single(store.clone()));
            let body = serde_json::json!({
                "contributor_name": "Ann", "contributor_email": "ann@example.com",
                "anchor": {"rev": head, "start": start, "end": start + exact.len(),
                           "exact": exact, "prefix": "", "suffix": ""},
                "replacement": "X",
            });
            let post = |path: String, body: String| {
                use axum::http::Request;
                use tower::ServiceExt;
                let request = Request::post(path)
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap();
                router.clone().oneshot(request)
            };
            let made = post("/api/suggestions".to_string(), body.to_string());
            assert_eq!(made.await.unwrap().status(), StatusCode::CREATED);
            let id = store.read_comments().unwrap()[0]["id"].clone();
            let path = format!("/api/suggestions/{}/accept", id.as_str().unwrap());
            let accepted = post(path, "{}".to_string()).await.unwrap();
            assert_eq!(accepted.status(), StatusCode::OK, "{exact:?} {start}");
            assert_eq!(store.read_working_copy().unwrap(), expected);
            fs::remove_dir_all(&root).unwrap();
        }
    }

    /// Post a suggestion while the file is `on_disk`, on its `nth` text (from 0) that is
    /// `exact` with that context, naming HEAD as the browser does. Returns the response,
    /// and how many records are stored then.
    async fn suggest_on_disk(
        head: &str,
        on_disk: &str,
        (prefix, exact, suffix): (&str, &str, &str),
        nth: usize,
    ) -> (StatusCode, serde_json::Value, usize) {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let rev = init_doc_with_revision(&root, head, "test-contributor");
        fs::write(root.join("document.md"), on_disk).unwrap();
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let with_context = format!("{prefix}{exact}{suffix}");
        let (at, _) = on_disk.match_indices(&with_context).nth(nth).unwrap();
        let start = on_disk[..at + prefix.len()].chars().count();
        let body = serde_json::json!({
            "contributor_name": "Ann", "contributor_email": "ann@example.com",
            "anchor": {"rev": rev, "start": start, "end": start + exact.chars().count(),
                       "exact": exact, "prefix": prefix, "suffix": suffix},
            "replacement": "X", "from_rev": rev,
        });
        let resp = build_router(DocRegistry::single(store.clone()))
            .oneshot(
                Request::post("/api/suggestions")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let stored = store.read_comments().unwrap().len();
        fs::remove_dir_all(&root).unwrap();
        (status, serde_json::from_slice(&body).unwrap(), stored)
    }

    /// If the copy were removed, accepting could replace the original.
    #[tokio::test]
    async fn test_suggestion_on_an_uncommitted_copy_is_refused() {
        let head = "Intro.\n\nThe cost is 10.\n";
        let ten = ("The cost is ", "10", ".");
        let new_ten = ("The new cost is ", "10", ".");
        let long = "x ".repeat(31) + " ";
        let lines = "abcd\n".repeat(10) + "wxyz";
        let edited = "Intro.\n\nThe new cost is 10.\n\nThe new cost is 10.\n";
        for (head, on_disk, spot, nth) in [
            (head, format!("{head}\nThe cost is 10.\n"), ten, 1),
            (
                head,
                format!("{head}\nThe cost is 10.\n"),
                ("", "The cost is 10.", ""),
                1,
            ),
            // The original was edited too.
            (head, edited.to_string(), new_ten, 1),
            (head, edited.to_string(), new_ten, 0),
            // The copy has other line endings, or is wrapped differently.
            (
                head,
                format!("{head}\nThe cost is 10.\n").replace('\n', "\r\n"),
                ten,
                1,
            ),
            (
                head,
                format!("{head}\nThe cost\nis 10.\n"),
                ("The cost\nis ", "10", "."),
                0,
            ),
            // One more copy of text that was repeated already.
            (
                "Same.\n\nSame.\n",
                "Same.\n\nSame.\n\nSame.\n".to_string(),
                ("", "Same.", ""),
                2,
            ),
            // Decomposed in the file.
            (
                "A caf\u{e9}.\n",
                "A caf\u{e9}.\n\nA cafe\u{301}.\n".to_string(),
                ("A ", "cafe\u{301}", "."),
                0,
            ),
            // As the browser makes them in a file with a byte order mark.
            (
                "The cost is 10.\n\nMore.\n",
                "\u{feff}The cost is 10.\n\nThe cost is 10.\n\nMore.\n".to_string(),
                ("\nThe cost is ", "10", ""),
                0,
            ),
            (
                "Intro.\n\nThe cost is 10.\n",
                "\u{feff}The cost is 10.\n\nIntro.\n\nThe cost is 10.\n".to_string(),
                ("\u{feff}The cost is ", "10", ""),
                0,
            ),
            // Part of a word, without the rest of it as context.
            (
                "Intro.\n\nBuy items\n",
                "\u{feff}Intro.\n\nBuy items\n\nBuy items\n".to_string(),
                ("Buy ", "item", ""),
                1,
            ),
            // HEAD has part of a word, or of a block, at its offsets.
            (
                "Google it.\n\nGo\n",
                "Go\n\nGoogle it.\n\nGo\n".to_string(),
                ("", "Go", ""),
                0,
            ),
            (
                "Google it.\n\nGo\n",
                "\u{feff}Go\n\nGoogle it.\n\nGo\n".to_string(),
                ("", "Go", ""),
                0,
            ),
            (
                "Go fast.\n\nGo\n",
                "Go\n\nGo fast.\n\nGo\n".to_string(),
                ("", "Go", ""),
                0,
            ),
            // Its offsets fit HEAD only because the byte order mark counts.
            (
                "A.\n\nCost: 10.\n",
                "\u{feff}A\n\nCost: 10.\n\nCost: 10.\n".to_string(),
                ("Cost: ", "10", "."),
                0,
            ),
            // The context has fewer characters without the `\r`s, but still not the `A`.
            (
                &format!("A{lines}10.\n"),
                format!("A{lines}10.\n\nB{lines}10.\n").replace('\n', "\r\n"),
                (&lines.replace('\n', "\r\n"), "10", "."),
                1,
            ),
            // The context is cut within a decomposed character.
            (
                &format!("Caf\u{e9}{long}10.\n"),
                format!("Cafe\u{301}{long}10.\n\nCafe\u{301}{long}10.\n"),
                (&format!("\u{301}{long}"), "10", "."),
                1,
            ),
        ] {
            let (status, body, stored) = suggest_on_disk(head, &on_disk, spot, nth).await;
            assert_eq!(status, StatusCode::CONFLICT, "{on_disk:?} {body}");
            assert_eq!(body["code"], "UNCOMMITTED_COPY");
            let message = body["error"].as_str().unwrap();
            assert!(
                message.contains("Commit first, then suggest again"),
                "{message}"
            );
            assert_eq!(stored, 0, "{on_disk:?}");
        }
    }

    /// A client can name an older revision, and a document can have none.
    #[test]
    fn test_uncommitted_copy_check_without_an_anchor_on_head() {
        let root = tmp_dir();
        let first = init_doc_with_revision(&root, "A.\n\nSame.\n", "test-contributor");
        let store = Store::open_for_file(&root.join("document.md")).unwrap();
        let mut config = store.read_config().unwrap();
        config.author = Some(verso_core::store::AuthorConfig {
            name: "Ann".to_string(),
            email: "ann@example.com".to_string(),
        });
        store.write_config(&config).unwrap();
        store.overwrite_working_copy("Same.\n").unwrap();
        crate::ops::commit(&store, None, crate::ops::Agent(None)).unwrap();
        store.overwrite_working_copy("Same.\n\nSame.\n").unwrap();
        let is_refused = |rev: &str, start| {
            let anchor = Anchor {
                rev: rev.to_string(),
                start,
                end: start + 5,
                exact: "Same.".to_string(),
                prefix: String::new(),
                suffix: String::new(),
            };
            let refusal = check_uncommitted_copy(&store, &anchor);
            refusal.unwrap_or_else(|e| panic!("{}", e.0)).is_some()
        };
        // It was made on that revision's text.
        assert!(!is_refused(&first, 4));
        assert!(is_refused(&first, 7));
        fs::write(root.join(".verso.document/HEAD"), "null\n").unwrap();
        assert!(is_refused("", 0));
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_suggestion_on_text_that_was_not_copied_is_accepted() {
        let head = "Intro.\n\nThe cost is 10.\n";
        let ten = ("The cost is ", "10", ".");
        let twice = "# Notes\n\nA.\n\n# Notes\n\nB.\n";
        let notes = ("", "Notes", "");
        let copied = format!("{head}\nThe cost is 10.\n");
        for (head, on_disk, spot, nth) in [
            // Repeated in HEAD just as often.
            (twice, format!("New.\n\n{twice}"), notes, 1),
            // Unique, and edited or moved.
            (
                head,
                "Intro.\n\nThe new cost is 10.\n".to_string(),
                ("The new cost is ", "10", "."),
                0,
            ),
            (head, "The cost is 10.\n\nIntro.\n".to_string(), ten, 0),
            (head, format!("{head}\nMore.\n"), ("", "More.", ""), 0),
            // Nothing uncommitted.
            (twice, twice.to_string(), notes, 1),
            (twice, twice.replace('\n', "\r\n"), notes, 1),
            (twice, format!("\u{feff}{twice}"), notes, 1),
            (
                twice,
                format!("\u{feff}{}", twice.replace('\n', "\r\n")),
                notes,
                1,
            ),
            // The original, where it was committed. The copy is elsewhere.
            (head, copied.clone(), ten, 0),
            (head, copied.replace('\n', "\r\n"), ten, 0),
            (head, format!("\u{feff}{copied}"), ten, 0),
            (
                head,
                copied.replace(".\n", ". \n"),
                ("The cost is ", "10", ". "),
                0,
            ),
            // Only part of another number.
            (
                "A.\n\n- 10\n",
                "New 10.5.\n\nA.\n\n- 10\n".to_string(),
                ("", "10", ""),
                1,
            ),
            (
                "A.\n\n- 10\n",
                "New 5,10.\n\nA.\n\n- 10\n".to_string(),
                ("", "10", ""),
                1,
            ),
            // Only part of another word.
            (
                "- Rust\n\nGoogle it.\n",
                "- Go\n\nGoogle it.\n".to_string(),
                ("", "Go", ""),
                0,
            ),
            // As the browser makes it in a file with a byte order mark.
            (
                "Notes\n\nA.\n\nNotes\n",
                "\u{feff}New.\n\nNotes\n\nA.\n\nNotes\n".to_string(),
                ("\n", "Notes", ""),
                1,
            ),
        ] {
            let (status, body, stored) = suggest_on_disk(head, &on_disk, spot, nth).await;
            assert_eq!(status, StatusCode::CREATED, "{on_disk:?} {body}");
            assert_eq!(stored, 1);
        }
    }

    /// Accept the suggestion `a` on `spots`, made on `head`, after the file became
    /// `on_disk`. Returns the response's status, the file, and the status of `b`, if
    /// there are two. Each spot is an anchor's `(exact, start, prefix, suffix)`.
    async fn accept_on_disk(
        head: &str,
        on_disk: &str,
        spots: &[(&str, usize, &str, &str)],
    ) -> (StatusCode, String, Option<String>) {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let rev = init_doc_with_revision(&root, head, "test-contributor");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        for (id, (exact, start, prefix, suffix)) in ["a", "b"].iter().zip(spots) {
            let s = serde_json::json!({
                "id": id, "type": "suggestion", "contributor": "test-contributor",
                "created_at": "2025-01-01T00:00:00.000Z",
                "last_modified": "2025-01-01T00:00:00.000Z",
                "anchor": {"rev": rev, "start": start, "end": start + exact.chars().count(),
                           "exact": exact, "prefix": prefix, "suffix": suffix},
                "replacement": "X", "status": "pending",
                "applied_at": null, "applied_in_rev": null
            });
            store.append_comment(&s.to_string()).unwrap();
        }
        store.overwrite_working_copy(on_disk).unwrap();
        let resp = build_router(DocRegistry::single(store.clone()))
            .oneshot(
                Request::post("/api/suggestions/a/accept")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let records = store.read_comments().unwrap();
        let other = records.iter().find(|r| r["id"] == "b");
        let other = other.map(|r| r["status"].as_str().unwrap().to_string());
        let after = store.read_working_copy().unwrap();
        fs::remove_dir_all(&root).unwrap();
        (resp.status(), after, other)
    }

    /// The shorter one can't be located for certain in the edited file, as there is
    /// another `Hello`, but both were made on the same text.
    #[tokio::test]
    async fn test_accept_marks_an_overlap_that_only_the_offsets_show() {
        let head = "Hello world. Hello xyz.\n";
        let edited = format!("{head}\nMore.\n");
        let long = ("Hello world", 0, "", ". Hello xyz.");
        for (other, status) in [
            (("Hello", 0, "", " world. Hello xyz."), "not_applicable"),
            (("Hello", 13, "Hello world. ", " xyz."), "pending"),
            // It overlaps, but wasn't made on this text.
            (("Hello", 2, "Oh", ""), "pending"),
        ] {
            let (code, after, found) = accept_on_disk(head, &edited, &[long, other]).await;
            assert_eq!(code, StatusCode::OK);
            assert_eq!(after, "X. Hello xyz.\n\nMore.\n");
            assert_eq!(found.as_deref(), Some(status), "{other:?}");
        }
    }

    #[tokio::test]
    async fn test_accept_on_decomposed_text() {
        let head = "Un Caf\u{e9} noir.\n";
        let on_disk = "Un Cafe\u{301} noir.\n";
        let cafe = ("Cafe\u{301}", 3, "Un ", " noir.");
        let (code, after, _) = accept_on_disk(head, on_disk, &[cafe]).await;
        assert_eq!((code, &*after), (StatusCode::OK, "Un X noir.\n"));
    }

    #[tokio::test]
    async fn test_accept_replaces_only_the_spaces_that_were_anchored() {
        let spot = ("a ", 0, "", " b");
        let (code, after, _) = accept_on_disk("a  b\n", "New.\n\na  b\n", &[spot]).await;
        assert_eq!((code, &*after), (StatusCode::OK, "New.\n\nX b\n"));
    }

    /// The suggestion was made on an uncommitted copy of the paragraph, which was
    /// then removed.
    #[tokio::test]
    async fn test_accept_refuses_a_suggestion_on_a_copy_that_is_gone() {
        let head = "Intro.\n\nThe cost is 10.\n";
        for spot in [
            ("10", 37, "The cost is ", "."),
            ("The cost is 10.", 25, "", ""),
        ] {
            for on_disk in [head.to_string(), format!("{head}\nMore.\n")] {
                let (code, after, _) = accept_on_disk(head, &on_disk, &[spot]).await;
                assert_eq!((code, after), (StatusCode::CONFLICT, on_disk));
            }
        }
    }

    /// The space after the text is not in the canonical text, where only the other
    /// `Todo` is followed by one.
    #[tokio::test]
    async fn test_accept_never_replaces_a_copy_when_a_trailing_space_is_the_context() {
        let head = "Intro.\n\nTodo list for later.\n";
        let on_disk = format!("Todo \n\n{head}");
        let (code, after, _) = accept_on_disk(head, &on_disk, &[("Todo", 0, "", " ")]).await;
        assert_eq!((code, after), (StatusCode::OK, format!("X\n\n{head}")));
    }

    #[test]
    fn test_changed_ranges_leaves_out_what_stays() {
        let text = "- [ ] a\n- [ ] a\n";
        let changed = |at, new| changed_ranges(text, at, new);
        assert_eq!(changed(0..8, "- [x] a\n"), [3..4, 3..4]);
        assert_eq!(changed(0..8, ""), [0..8, 0..8]);
        assert_eq!(changed(0..16, "- [ ] a\n"), [8..16, 0..8]);
        assert_eq!(changed(6..7, "a b"), [7..7, 7..7]);
        assert!(changed(0..8, "- [ ] a\n").is_empty());
    }

    /// As above, when an edit in the browser removes the copy.
    #[tokio::test]
    async fn test_edit_that_removes_a_copy_leaves_its_suggestion_behind() {
        // The second paragraph, then the first, whose offsets the second one gets.
        for (start, exact, prefix, gone) in [
            (14, "\nSame.\n", "Same.\n", "second"),
            (8, "Same.\n\n", "Intro.\n\n", "first"),
        ] {
            assert_edit_leaves_suggestion_behind(start, exact, prefix, gone).await;
        }
    }

    async fn assert_edit_leaves_suggestion_behind(
        start: usize,
        exact: &str,
        prefix: &str,
        gone: &str,
    ) {
        let root = tmp_dir();
        let head = "Intro.\n\nSame.\n";
        let rev = init_doc_with_revision(&root, head, "test-contributor");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let copied = "Intro.\n\nSame.\n\nSame.\n";
        store.overwrite_working_copy(copied).unwrap();
        for (id, start) in [("first", 8), ("second", 15)] {
            let s = serde_json::json!({
                "id": id, "type": "suggestion", "contributor": "test-contributor",
                "created_at": "2025-01-01T00:00:00.000Z",
                "last_modified": "2025-01-01T00:00:00.000Z",
                "anchor": {"rev": rev, "start": start, "end": start + 5,
                           "exact": "Same.", "prefix": "", "suffix": ""},
                "replacement": "X", "status": "pending", "anchor_state": "attached",
            });
            store.append_comment(&s.to_string()).unwrap();
        }
        let (status, resp) = post_edits(
            &edits_state(store.clone()),
            serde_json::json!({
                "base_rev": rev,
                "edits": [{"anchor": {
                    "rev": rev, "start": start, "end": start + exact.len(), "exact": exact,
                    "prefix": prefix, "suffix": "",
                }, "replacement": ""}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(store.read_working_copy().unwrap(), head);
        for record in store.read_comments().unwrap() {
            let start = if record["id"] == "first" { 8 } else { 15 };
            // Only the first paragraph can be left where it was.
            let is_kept = record["id"] == "first" && gone == "second";
            let state = if is_kept { "attached" } else { "stale" };
            assert_eq!(record["anchor_state"], state, "{record}");
            assert_eq!(record["anchor"]["start"], start);
            assert_eq!(record["anchor"]["rev"], rev.as_str());
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// Deleting a middle list item drops its emptied line, so the list stays
    /// tight, and the overlap pass sees the widened span: a suggestion on the
    /// trailing spaces the deletion leaves behind is marked not_applicable.
    #[tokio::test]
    async fn test_accept_whole_line_deletion_drops_line() {
        let (wc, records) = accept_in_serve(
            "- a\n- b  \n- c\n",
            &[
                ("del", "- b", "- a\n", "  \n- c\n", ""),
                ("ws", "  ", "- a\n- b", "\n- c\n", " "),
                ("next", "- c", "- b  \n", "\n", "- d"),
            ],
            "del",
        )
        .await;
        assert_eq!(wc, "- a\n- c\n");
        let ws = records.iter().rev().find(|c| c["id"] == "ws").unwrap();
        assert_eq!(ws["status"], "not_applicable");
        // The next line starts where the widened span ends: no overlap.
        let next = records.iter().rev().find(|c| c["id"] == "next").unwrap();
        assert_eq!(next["status"], "pending");
    }

    /// A partial-line deletion keeps its newline, so the rest of the line
    /// doesn't merge with the next one.
    #[tokio::test]
    async fn test_accept_partial_line_deletion_keeps_newline() {
        let (wc, _) = accept_in_serve(
            "a. tail\nb\n",
            &[("del", ". tail", "a", "\nb\n", "")],
            "del",
        )
        .await;
        assert_eq!(wc, "a\nb\n");
    }

    /// Two overlapping pending suggestions: accepting the first must mark the second
    /// `not_applicable` and must not double-append or misclassify anything via reanchor.
    #[tokio::test]
    async fn test_accept_suggestion_marks_overlap_not_applicable() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let initial_head = init_doc_with_revision(&root, "Hello World\n", "test-contributor");

        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();

        // First suggestion: replace "Hello" with "Hi"
        let s1 = serde_json::json!({
            "id": "s1111111111111111",
            "type": "suggestion",
            "contributor": "test-contributor",
            "contributor_name": "Test User",
            "contributor_email": "test@example.com",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": {"rev": initial_head, "start": 0, "end": 5, "exact": "Hello", "prefix": "", "suffix": " World"},
            "replacement": "Hi",
            "status": "pending",
            "applied_at": null,
            "applied_in_rev": null
        });
        // Second suggestion: overlaps with the first (also targets "Hello")
        let s2 = serde_json::json!({
            "id": "s2222222222222222",
            "type": "suggestion",
            "contributor": "other-contributor",
            "contributor_name": "Other User",
            "contributor_email": "other@example.com",
            "created_at": "2025-01-01T00:00:01.000Z",
            "last_modified": "2025-01-01T00:00:01.000Z",
            "anchor": {"rev": initial_head, "start": 0, "end": 5, "exact": "Hello", "prefix": "", "suffix": " World"},
            "replacement": "Hey",
            "status": "pending",
            "applied_at": null,
            "applied_in_rev": null
        });
        store_raw
            .append_comment(&serde_json::to_string(&s1).unwrap())
            .unwrap();
        store_raw
            .append_comment(&serde_json::to_string(&s2).unwrap())
            .unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store.clone());
        let router = build_router(state);

        // Accept the first suggestion
        let resp = router
            .oneshot(
                Request::post("/api/suggestions/s1111111111111111/accept")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(body["status"], "accepted");
        assert!(!body["applied_in_rev"].is_null());

        // Read comments back; verify exactly one accepted and one not_applicable.
        let comments = store.read_comments().unwrap();
        let s1_final = comments
            .iter()
            .find(|c| c["id"] == "s1111111111111111")
            .unwrap();
        let s2_final = comments
            .iter()
            .find(|c| c["id"] == "s2222222222222222")
            .unwrap();
        assert_eq!(s1_final["status"], "accepted");
        assert_eq!(s2_final["status"], "not_applicable");

        // Each suggestion ID must appear exactly once in the de-duplicated view
        // (last-record-wins means read_comments returns one entry per ID).
        let s1_count = comments
            .iter()
            .filter(|c| c["id"] == "s1111111111111111")
            .count();
        let s2_count = comments
            .iter()
            .filter(|c| c["id"] == "s2222222222222222")
            .count();
        assert_eq!(s1_count, 1, "s1 must appear exactly once");
        assert_eq!(s2_count, 1, "s2 must appear exactly once");

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_reject_suggestion() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        // Write a suggestion directly to comments.jsonl
        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();
        let suggestion_id = "deadbeef12345678";
        let suggestion = serde_json::json!({
            "id": suggestion_id,
            "type": "suggestion",
            "contributor": "anonymous",
            "contributor_name": "Anonymous",
            "contributor_email": "",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": {"rev": "abc", "start": 0, "end": 5, "exact": "Hello", "prefix": "", "suffix": " World"},
            "replacement": "Hi",
            "status": "pending",
            "applied_at": null,
            "applied_in_rev": null
        });
        store_raw
            .append_comment(&serde_json::to_string(&suggestion).unwrap())
            .unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::post(format!("/api/suggestions/{}/reject", suggestion_id))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(body["status"], "rejected");

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_comment_no_from_rev_succeeds() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let body = serde_json::json!({"body": "hello"});
        let resp = router
            .oneshot(
                Request::post("/api/comments")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CREATED);
        let comment: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert!(
            comment["resolved_at"].is_null(),
            "resolved_at must be null on creation"
        );
        assert!(
            comment["resolved_by"].is_null(),
            "resolved_by must be null on creation"
        );
        assert!(
            comment["deleted_at"].is_null(),
            "deleted_at must be null on creation"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_comment_matching_from_rev_succeeds() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();
        store_raw.write_head("abc123rev").unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let body = serde_json::json!({"body": "hello", "from_rev": "abc123rev"});
        let resp = router
            .oneshot(
                Request::post("/api/comments")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CREATED);
        let comment: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert!(
            comment["resolved_at"].is_null(),
            "resolved_at must be null on creation"
        );
        assert!(
            comment["resolved_by"].is_null(),
            "resolved_by must be null on creation"
        );
        assert!(
            comment["deleted_at"].is_null(),
            "deleted_at must be null on creation"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_comment_stale_from_rev_returns_409() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();
        store_raw.write_head("currentrev").unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let body = serde_json::json!({"body": "hello", "from_rev": "oldrev"});
        let resp = router
            .oneshot(
                Request::post("/api/comments")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let json: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(json["error"], "stale_revision");
        assert_eq!(json["head"], "currentrev");

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_suggestion_stale_from_rev_returns_409() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();
        store_raw.write_head("currentrev").unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let body = serde_json::json!({
            "replacement": "new text",
            "anchor": {
                "rev": "abc123",
                "start": 0,
                "end": 5,
                "exact": "Hello",
                "prefix": "",
                "suffix": " World"
            },
            "from_rev": "oldrev"
        });
        let resp = router
            .oneshot(
                Request::post("/api/suggestions")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let json: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(json["error"], "stale_revision");
        assert_eq!(json["head"], "currentrev");

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_get_doc_etag_header() {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();
        store_raw.write_head("headrevid").unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::get("/api/doc")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let etag = resp.headers().get(header::ETAG).unwrap().to_str().unwrap();
        assert_eq!(etag, "\"headrevid\"");

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_get_comments_etag_header() {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();
        store_raw.write_head("headrevid").unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::get("/api/comments")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let etag = resp.headers().get(header::ETAG).unwrap().to_str().unwrap();
        assert_eq!(etag, "\"headrevid\"");

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_suggestion_matching_from_rev_succeeds() {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();
        store_raw.write_head("abc123rev").unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let body = serde_json::json!({
            "replacement": "new text",
            "anchor": {
                "rev": "abc123",
                "start": 0,
                "end": 5,
                "exact": "Hello",
                "prefix": "",
                "suffix": " World"
            },
            "from_rev": "abc123rev"
        });
        let resp = router
            .oneshot(
                Request::post("/api/suggestions")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CREATED);
        fs::remove_dir_all(&root).unwrap();
    }

    /// Spec §16.2: a suggestion's `exact` must be the source text of
    /// `anchor.rev` at its offsets; rendered text (markup stripped) is a 422.
    #[tokio::test]
    async fn test_post_suggestion_rejects_exact_not_matching_source() {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let head = init_doc_with_revision(&root, "the `code` here\n", "test-contributor");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store.clone());
        let router = build_router(state);
        let post = |exact: &str, end: usize| {
            let body = serde_json::json!({
                "replacement": "x",
                "anchor": {"rev": head, "start": 4, "end": end, "exact": exact, "prefix": "", "suffix": ""},
            });
            Request::post("/api/suggestions")
                .header("Content-Type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap()
        };

        let resp = router.clone().oneshot(post("code", 8)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(store.read_comments().unwrap().is_empty());

        let resp = router.clone().oneshot(post("`code`", 10)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);

        // An uncommitted edit shifts offsets: the UI sends working-copy offsets
        // under HEAD's ID, which must be accepted.
        store
            .overwrite_working_copy("# Longer heading\nthe `code` here\n")
            .unwrap();
        let shifted = serde_json::json!({
            "replacement": "y",
            "anchor": {"rev": head, "start": 21, "end": 27, "exact": "`code`", "prefix": "", "suffix": ""},
        });
        let resp = router
            .oneshot(
                Request::post("/api/suggestions")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(shifted.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        fs::remove_dir_all(&root).unwrap();
    }

    /// An empty `anchor.exact` is refused even when `anchor.rev` is unknown,
    /// which skips the exact-text check.
    #[tokio::test]
    async fn test_post_suggestion_empty_exact_returns_400() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store.clone());
        let router = build_router(state);

        let body = serde_json::json!({
            "replacement": "new text",
            "anchor": {
                "rev": "abc123",
                "start": 5,
                "end": 6,
                "exact": "",
                "prefix": "Hello",
                "suffix": " World"
            }
        });
        let resp = router
            .oneshot(
                Request::post("/api/suggestions")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let json: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert!(
            json["error"].as_str().unwrap().contains("anchor.exact"),
            "{json}"
        );
        assert!(!store
            .read_comments()
            .unwrap()
            .iter()
            .any(|v| v["type"] == "suggestion"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_suggestion_zero_length_anchor_returns_400() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let body = serde_json::json!({
            "replacement": "new text",
            "anchor": {
                "rev": "abc123",
                "start": 5,
                "end": 5,
                "exact": "x",
                "prefix": "Hello",
                "suffix": " World"
            }
        });
        let resp = router
            .oneshot(
                Request::post("/api/suggestions")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let json: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert!(json["error"].as_str().unwrap().contains("anchor.end"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_suggestion_inverted_anchor_returns_400() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let body = serde_json::json!({
            "replacement": "new text",
            "anchor": {
                "rev": "abc123",
                "start": 10,
                "end": 5,
                "exact": "Hello",
                "prefix": "",
                "suffix": " World"
            }
        });
        let resp = router
            .oneshot(
                Request::post("/api/suggestions")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let json: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert!(json["error"].as_str().unwrap().contains("anchor.end"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_comment_from_rev_against_no_head_returns_409() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        // Document with no committed revision (HEAD is null)
        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        // Any from_rev against an uncommitted document should 409
        let body = serde_json::json!({"body": "hello", "from_rev": "somerev"});
        let resp = router
            .oneshot(
                Request::post("/api/comments")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let json: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(json["error"], "stale_revision");
        assert!(
            json["head"].is_null(),
            "head should be null when no revision committed"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    fn idempotency_test_router(root: &Path) -> (Router, Arc<Store>, broadcast::Receiver<String>) {
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store.clone());
        let rx = state.default_doc().unwrap().tx.subscribe();
        (build_router(state), store, rx)
    }

    async fn post_json(
        router: &Router,
        path: &str,
        body: &serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;
        let resp = router
            .clone()
            .oneshot(
                Request::post(path)
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let json =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        (status, json)
    }

    fn client_created_at() -> String {
        crate::time::now_iso8601()
    }

    fn count_items(store: &Store, kind: &str) -> usize {
        store
            .read_comments()
            .unwrap()
            .iter()
            .filter(|v| v["type"] == kind)
            .count()
    }

    #[tokio::test]
    async fn test_post_suggestion_retry_with_same_created_at_is_idempotent() {
        let root = tmp_dir();
        init_doc(&root);
        let (router, store, mut rx) = idempotency_test_router(&root);

        let created_at = client_created_at();
        let body = serde_json::json!({
            "replacement": "Howdy",
            "anchor": {"rev": "r", "start": 0, "end": 5, "exact": "Hello", "prefix": "", "suffix": " World"},
            "created_at": created_at,
        });
        let (s1, j1) = post_json(&router, "/api/suggestions", &body).await;
        let (s2, j2) = post_json(&router, "/api/suggestions", &body).await;

        assert_eq!(s1, StatusCode::CREATED);
        assert_eq!(s2, StatusCode::OK);
        assert_eq!(j1["id"], j2["id"]);
        assert_eq!(j1["created_at"], created_at.as_str());
        assert_eq!(count_items(&store, "suggestion"), 1);
        // Only the first request is broadcast.
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_comment_retry_with_same_created_at_is_idempotent() {
        let root = tmp_dir();
        init_doc(&root);
        let (router, store, mut rx) = idempotency_test_router(&root);

        let body = serde_json::json!({
            "body": "nice",
            "anchor": {"rev": "r", "start": 0, "end": 5, "exact": "Hello", "prefix": "", "suffix": " World"},
            "created_at": client_created_at(),
        });
        let (s1, j1) = post_json(&router, "/api/comments", &body).await;
        let (s2, j2) = post_json(&router, "/api/comments", &body).await;

        assert_eq!(s1, StatusCode::CREATED);
        assert_eq!(s2, StatusCode::OK);
        assert_eq!(j1["id"], j2["id"]);
        assert_eq!(count_items(&store, "comment"), 1);
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_suggestion_retry_after_head_moved_returns_existing() {
        let root = tmp_dir();
        init_doc(&root);
        let (router, store, _rx) = idempotency_test_router(&root);
        store.write_head("rev1").unwrap();

        let body = serde_json::json!({
            "replacement": "Howdy",
            "anchor": {"rev": "rev1", "start": 0, "end": 5, "exact": "Hello", "prefix": "", "suffix": " World"},
            "from_rev": "rev1",
            "created_at": client_created_at(),
        });
        let (s1, j1) = post_json(&router, "/api/suggestions", &body).await;
        store.write_head("rev2").unwrap();
        let (s2, j2) = post_json(&router, "/api/suggestions", &body).await;

        assert_eq!(s1, StatusCode::CREATED);
        assert_eq!(s2, StatusCode::OK);
        assert_eq!(j1["id"], j2["id"]);
        assert_eq!(count_items(&store, "suggestion"), 1);

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_reject_after_future_created_at_keeps_last_modified_monotonic() {
        let root = tmp_dir();
        init_doc(&root);
        let (router, _store, _rx) = idempotency_test_router(&root);

        let future = (chrono::Utc::now() + chrono::Duration::minutes(5))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        let body = serde_json::json!({
            "replacement": "Howdy",
            "anchor": {"rev": "r", "start": 0, "end": 5, "exact": "Hello", "prefix": "", "suffix": " World"},
            "created_at": future,
        });
        let (_, created) = post_json(&router, "/api/suggestions", &body).await;
        assert_eq!(created["last_modified"], future.as_str());
        let id = created["id"].as_str().unwrap();
        let (status, rejected) = post_json(
            &router,
            &format!("/api/suggestions/{id}/reject"),
            &serde_json::json!({}),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        let lm = rejected["last_modified"].as_str().unwrap();
        assert!(
            lm > future.as_str(),
            "last_modified {lm} must be after {future}"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_items_with_unusable_created_at_use_server_time() {
        let root = tmp_dir();
        init_doc(&root);
        let (router, store, _rx) = idempotency_test_router(&root);

        let far_off = (chrono::Utc::now() - chrono::Duration::minutes(11))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        let cases = [
            serde_json::Value::Null,
            serde_json::json!("garbage"),
            serde_json::json!(far_off),
        ];
        for (i, created_at) in cases.iter().enumerate() {
            let before = chrono::Utc::now() - chrono::Duration::seconds(1);
            let mut sugg = serde_json::json!({
                "replacement": format!("r{i}"),
                "anchor": {"rev": "r", "start": 0, "end": 5, "exact": "Hello", "prefix": "", "suffix": " World"},
            });
            let mut comment = serde_json::json!({"body": format!("c{i}")});
            if !created_at.is_null() {
                sugg["created_at"] = created_at.clone();
                comment["created_at"] = created_at.clone();
            }
            for (path, body) in [("/api/suggestions", &sugg), ("/api/comments", &comment)] {
                let (status, json) = post_json(&router, path, body).await;
                assert_eq!(
                    status,
                    StatusCode::CREATED,
                    "{path} created_at={created_at}"
                );
                let stored =
                    chrono::DateTime::parse_from_rfc3339(json["created_at"].as_str().unwrap())
                        .unwrap()
                        .with_timezone(&chrono::Utc);
                assert!(
                    stored >= before,
                    "{path} created_at={created_at} used {stored}"
                );
            }
        }
        assert_eq!(count_items(&store, "suggestion"), 3);
        assert_eq!(count_items(&store, "comment"), 3);

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_comment_broadcasts_ws_event() {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let mut rx = state.default_doc().unwrap().tx.subscribe();
        let router = build_router(state);

        let body = serde_json::json!({"body": "live comment"});
        let resp = router
            .oneshot(
                Request::post("/api/comments")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CREATED);

        let msg = rx
            .try_recv()
            .expect("broadcast should have been sent after post_comment");
        let event: serde_json::Value = serde_json::from_str(&msg).unwrap();
        assert_eq!(event["type"], "comment");
        assert_eq!(event["comment"]["body"], "live comment");
        assert_eq!(event["comment"]["type"], "comment");

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_comment_zero_length_anchor_returns_400() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        // start == end: zero-length selection, invalid per spec.
        // exact is set to a non-empty value to confirm the rejection is about
        // the offset constraint, not about the empty string.
        let body = serde_json::json!({
            "body": "hello",
            "anchor": {
                "rev": "abc123",
                "start": 5,
                "end": 5,
                "exact": "x",
                "prefix": "Hello",
                "suffix": " World"
            }
        });
        let resp = router
            .oneshot(
                Request::post("/api/comments")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let json: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert!(json["error"].as_str().unwrap().contains("anchor.end"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_comment_inverted_anchor_returns_400() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        // end < start: inverted selection, invalid per spec
        let body = serde_json::json!({
            "body": "hello",
            "anchor": {
                "rev": "abc123",
                "start": 10,
                "end": 5,
                "exact": "Hello",
                "prefix": "",
                "suffix": " World"
            }
        });
        let resp = router
            .oneshot(
                Request::post("/api/comments")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let json: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert!(json["error"].as_str().unwrap().contains("anchor.end"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_comment_malformed_anchor_returns_400() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        // start is a string instead of a number — unparseable anchor
        let body = serde_json::json!({
            "body": "hello",
            "anchor": {
                "rev": "abc123",
                "start": "not-a-number",
                "end": 5,
                "exact": "Hello",
                "prefix": "",
                "suffix": " World"
            }
        });
        let resp = router
            .oneshot(
                Request::post("/api/comments")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let json: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert!(json["error"].as_str().unwrap().contains("invalid anchor"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_get_doc_no_etag_when_no_head() {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        // No write_head call — document has no committed revision
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::get("/api/doc")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get(header::ETAG).is_none());

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_push_no_remote_returns_no_remote_code() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        // No remote configured → 409 with {"error": "...", "code": "no_remote"}
        let resp = router
            .oneshot(
                Request::post("/api/push")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["code"], "no_remote", "got: {}", json);
        let command = json["command"].as_str().unwrap_or("");
        assert!(
            command.starts_with("verso share ") && command.ends_with("document.md"),
            "expected a runnable share command naming the file, got: {}",
            command
        );
        assert!(
            json.get("error").and_then(|e| e.as_str()).is_some(),
            "expected {{\"error\": \"...\"}} body, got: {}",
            json
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_get_share_reports_whether_a_remote_exists() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;
        use verso_core::store::RemoteConfig;

        let root = tmp_dir();
        init_named_doc(&root, "demo", "# Demo\n");
        init_named_doc(&root, "spec", "# Spec\n");
        let state = DocRegistry::new(discover_workspace(&root).unwrap(), ServeScope::Workspace);
        let (demo_api, spec_api) = ["demo", "spec"]
            .map(|p| format!("{}/api", doc_at(&state, p).page_path()))
            .into();
        let spec = doc_at(&state, "spec").store.clone();
        let mut config = spec.read_config().unwrap();
        config.remotes.insert(
            "origin".to_string(),
            RemoteConfig {
                url: "https://example.com".to_string(),
                doc_id: "abc".to_string(),
                ..Default::default()
            },
        );
        spec.write_config(&config).unwrap();
        let router = build_router(state);

        let get_json = |uri: String| {
            let router = router.clone();
            async move {
                let resp = router
                    .oneshot(Request::get(&uri).body(axum::body::Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK, "GET {uri}");
                let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()
            }
        };

        // No remote: a 200 that says so, with the command that publishes it.
        for uri in ["/api/share".to_string(), format!("{demo_api}/share")] {
            let json = get_json(uri.clone()).await;
            assert_eq!(json["shared"], false, "{uri}: {json}");
            let command = json["command"].as_str().unwrap_or("");
            assert!(
                command.starts_with("verso share ") && command.ends_with("demo.md"),
                "{uri}: {json}"
            );
        }

        let json = get_json(format!("{spec_api}/share")).await;
        assert_eq!(json["shared"], true, "{json}");
        assert!(json.get("command").is_none(), "{json}");

        let resp = router
            .oneshot(
                Request::get("/d/nope/api/share")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_workspace_root_redirects_to_document_list() {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_named_doc(&root, "demo", "# Demo\n");
        init_named_doc(&root, "spec", "# Spec\n");

        let get_root = |scope: ServeScope| {
            let router = build_router(DocRegistry::new(discover_workspace(&root).unwrap(), scope));
            async move {
                router
                    .oneshot(
                        Request::get("/")
                            .header("Accept", "text/html")
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            }
        };

        // `--workspace`: the root is the list of documents.
        let resp = get_root(ServeScope::Workspace).await;
        assert!(resp.status().is_redirection(), "got {}", resp.status());
        assert_eq!(resp.headers()[header::LOCATION], "/home");

        // A served directory keeps its default document at `/`.
        let resp = get_root(ServeScope::Folder).await;
        assert_eq!(resp.status(), StatusCode::OK);

        fs::remove_dir_all(&root).unwrap();

        // A workspace holding one document has nothing to list: it shows
        // that document at `/`.
        let root = tmp_dir();
        init_named_doc(&root, "demo", "# Demo\n");
        let resp = build_router(DocRegistry::new(
            discover_workspace(&root).unwrap(),
            ServeScope::Workspace,
        ))
        .oneshot(
            Request::get("/")
                .header("Accept", "text/html")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_push_remote_no_doc_id_returns_error() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;
        use verso_core::store::RemoteConfig;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        // Write a remote with an empty doc_id
        let mut config = store.read_config().unwrap();
        config.remotes.insert(
            "origin".to_string(),
            RemoteConfig {
                url: "https://example.com".to_string(),
                doc_id: String::new(),
                ..Default::default()
            },
        );
        store.write_config(&config).unwrap();

        let state = DocRegistry::single(store);
        let router = build_router(state);

        // Remote exists but has no doc_id → 409 with {"error": "..."}
        let resp = router
            .oneshot(
                Request::post("/api/push")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            json.get("code").is_none(),
            "misconfigured remote is not the no_remote case, got: {}",
            json
        );
        let error = json.get("error").and_then(|e| e.as_str()).unwrap_or("");
        assert!(
            error.contains("remote 'origin' has no doc_id")
                && error.contains("to create the document on https://example.com"),
            "expected doc_id error message, got: {}",
            error
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_sync_status_endpoint_reports_disabled_by_default() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::get("/api/sync-status")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        // All spec fields must be present, even when sync is disabled.
        assert_eq!(json.get("enabled").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(json.get("state").and_then(|v| v.as_str()), Some("disabled"));
        assert!(json.get("local_head").map(|v| v.is_null()).unwrap_or(false));
        assert!(json
            .get("remote_head")
            .map(|v| v.is_null())
            .unwrap_or(false));
        assert!(json
            .get("last_synced_at")
            .map(|v| v.is_null())
            .unwrap_or(false));
        assert!(json.get("error").map(|v| v.is_null()).unwrap_or(false));

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_sync_status_reports_synced_when_heads_match() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        store.write_head("abc123").unwrap();

        let state = single_with_sync(
            store,
            SyncStatus::Idle {
                interval_millis: 30_000,
                last_sync_at: Some("2026-04-17T12:00:00Z".to_string()),
                last_event: Some("no change".to_string()),
            },
            Some("abc123".to_string()),
        );
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::get("/api/sync-status")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json.get("enabled").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(json.get("state").and_then(|v| v.as_str()), Some("synced"));
        assert_eq!(
            json.get("local_head").and_then(|v| v.as_str()),
            Some("abc123")
        );
        assert_eq!(
            json.get("remote_head").and_then(|v| v.as_str()),
            Some("abc123")
        );
        assert_eq!(
            json.get("last_synced_at").and_then(|v| v.as_str()),
            Some("2026-04-17T12:00:00Z")
        );
        assert!(json.get("error").map(|v| v.is_null()).unwrap_or(false));

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_sync_status_reports_error_with_message() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());

        let state = single_with_sync(
            store,
            SyncStatus::Error {
                interval_millis: 30_000,
                last_sync_at: Some("2026-04-17T12:00:00Z".to_string()),
                message: "connection refused".to_string(),
            },
            None,
        );
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::get("/api/sync-status")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json.get("enabled").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(json.get("state").and_then(|v| v.as_str()), Some("error"));
        assert_eq!(
            json.get("error").and_then(|v| v.as_str()),
            Some("connection refused")
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_sync_status_reports_conflict_with_message() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());

        let state = single_with_sync(
            store,
            SyncStatus::Conflict {
                interval_millis: 30_000,
                last_sync_at: Some("2026-04-17T12:00:00Z".to_string()),
                message: "merge conflict in body".to_string(),
            },
            Some("rev-remote".to_string()),
        );
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::get("/api/sync-status")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json.get("enabled").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(json.get("state").and_then(|v| v.as_str()), Some("conflict"));
        assert_eq!(
            json.get("error").and_then(|v| v.as_str()),
            Some("merge conflict in body")
        );

        fs::remove_dir_all(&root).unwrap();
    }

    fn make_revision_chain(store: &Store) -> (String, String) {
        use verso_core::canon::content_hash;
        use verso_core::objects::Revision;

        let parent_content = "# parent\n";
        let parent_hash = content_hash(parent_content);
        store
            .store_object(&parent_hash, parent_content.as_bytes())
            .unwrap();
        let parent_id = Revision::compute_id(&[], "alice", Some("initial"), &parent_hash, &[]);
        let parent_rev = Revision {
            rev_id: parent_id.clone(),
            parents: vec![],
            contributor: "alice".to_string(),
            message: Some("initial".to_string()),
            content_hash: parent_hash,
            assets: vec![],
            created_at: "2026-04-17T10:00:00Z".to_string(),
            session: None,
        };
        store.store_revision(&parent_rev).unwrap();

        let child_content = "# child\n";
        let child_hash = content_hash(child_content);
        store
            .store_object(&child_hash, child_content.as_bytes())
            .unwrap();
        let child_id = Revision::compute_id(
            std::slice::from_ref(&parent_id),
            "alice",
            Some("update"),
            &child_hash,
            &[],
        );
        let child_rev = Revision {
            rev_id: child_id.clone(),
            parents: vec![parent_id.clone()],
            contributor: "alice".to_string(),
            message: Some("update".to_string()),
            content_hash: child_hash,
            assets: vec![],
            created_at: "2026-04-17T11:00:00Z".to_string(),
            session: None,
        };
        store.store_revision(&child_rev).unwrap();
        (parent_id, child_id)
    }

    #[tokio::test]
    async fn test_sync_status_reports_ahead_when_local_advanced() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());

        let (parent_id, child_id) = make_revision_chain(&store);
        store.write_head(&child_id).unwrap();

        let state = single_with_sync(
            store,
            SyncStatus::Idle {
                interval_millis: 30_000,
                last_sync_at: Some("2026-04-17T10:30:00Z".to_string()),
                last_event: Some("no change".to_string()),
            },
            Some(parent_id.clone()),
        );
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::get("/api/sync-status")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json.get("state").and_then(|v| v.as_str()), Some("ahead"));
        assert_eq!(
            json.get("local_head").and_then(|v| v.as_str()),
            Some(child_id.as_str())
        );
        assert_eq!(
            json.get("remote_head").and_then(|v| v.as_str()),
            Some(parent_id.as_str())
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_sync_status_reports_behind_when_remote_advanced() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());

        let (parent_id, child_id) = make_revision_chain(&store);
        // Local stays at parent; remote head is the newer child.
        store.write_head(&parent_id).unwrap();

        let state = single_with_sync(
            store,
            SyncStatus::Idle {
                interval_millis: 30_000,
                last_sync_at: Some("2026-04-17T10:30:00Z".to_string()),
                last_event: Some("no change".to_string()),
            },
            Some(child_id.clone()),
        );
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::get("/api/sync-status")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json.get("state").and_then(|v| v.as_str()), Some("behind"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_sync_status_reports_behind_when_local_has_no_head() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        // Local has no HEAD; remote has observed a head. Local is strictly behind.

        let state = single_with_sync(
            store,
            SyncStatus::Idle {
                interval_millis: 30_000,
                last_sync_at: Some("2026-04-17T12:00:00Z".to_string()),
                last_event: Some("no change".to_string()),
            },
            Some("remote-rev-id".to_string()),
        );
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::get("/api/sync-status")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json.get("state").and_then(|v| v.as_str()), Some("behind"));
        assert!(json.get("local_head").map(|v| v.is_null()).unwrap_or(false));
        assert_eq!(
            json.get("remote_head").and_then(|v| v.as_str()),
            Some("remote-rev-id")
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_sync_status_reports_error_when_ancestor_check_fails() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        // Heads point at revisions that don't exist in the object store,
        // so is_ancestor will fail when reading.
        store.write_head("local-nonexistent-rev").unwrap();

        let state = single_with_sync(
            store,
            SyncStatus::Idle {
                interval_millis: 30_000,
                last_sync_at: Some("2026-04-17T12:00:00Z".to_string()),
                last_event: Some("no change".to_string()),
            },
            Some("remote-nonexistent-rev".to_string()),
        );
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::get("/api/sync-status")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        // When the DAG walk fails we must NOT report "synced" with unequal heads;
        // surface it as an error so clients aren't misled.
        assert_eq!(json.get("state").and_then(|v| v.as_str()), Some("error"));
        assert!(json
            .get("error")
            .and_then(|v| v.as_str())
            .map(|s| s.contains("ancestor check failed"))
            .unwrap_or(false));

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_sync_start_without_remote_reports_disabled_with_reason() {
        let root = tmp_dir();
        init_doc(&root);
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);

        let (push_tx, push_rx) = tokio::sync::mpsc::channel::<()>(16);
        start_sync_task(
            state.default_doc().unwrap(),
            SyncConfig {
                interval: std::time::Duration::from_secs(30),
            },
            push_rx,
            push_tx,
        )
        .await;

        match &*state.default_doc().unwrap().sync.read().await {
            SyncStatus::Disabled { reason } => {
                assert!(
                    reason.as_deref().unwrap_or("").contains("no remote"),
                    "reason should mention no remote: {:?}",
                    reason
                );
            }
            other => panic!("expected Disabled, got {:?}", other),
        }

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_sync_start_with_remote_missing_doc_id_reports_disabled() {
        let root = tmp_dir();
        init_doc(&root);
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let mut config = store.read_config().unwrap();
        config.remotes.insert(
            "work".to_string(),
            verso_core::store::RemoteConfig {
                url: "http://127.0.0.1:1".to_string(),
                doc_id: String::new(),
                ..Default::default()
            },
        );
        store.write_config(&config).unwrap();
        let state = DocRegistry::single(store);

        let (push_tx, push_rx) = tokio::sync::mpsc::channel::<()>(16);
        start_sync_task(
            state.default_doc().unwrap(),
            SyncConfig {
                interval: std::time::Duration::from_secs(30),
            },
            push_rx,
            push_tx.clone(),
        )
        .await;

        match &*state.default_doc().unwrap().sync.read().await {
            SyncStatus::Disabled { reason } => assert_eq!(
                reason.as_deref(),
                Some("remote 'work' has no doc_id"),
                "{:?}",
                reason
            ),
            other => panic!("expected Disabled, got {:?}", other),
        }
        // No sync task took the receiver.
        assert!(push_tx.is_closed());

        fs::remove_dir_all(&root).unwrap();
    }

    /// `verso serve --sync` of a replica from [`crate::sync::tests`].
    struct Serving {
        registry: Arc<DocRegistry>,
        events: broadcast::Receiver<String>,
        progress: SyncProgress,
    }

    impl Serving {
        fn new(store: &Store) -> Self {
            let store = Store::open_for_file(&store.working_copy_path()).unwrap();
            let registry = DocRegistry::single(Arc::new(store));
            let events = registry.default_doc().unwrap().tx.subscribe();
            Serving {
                registry,
                events,
                progress: SyncProgress::default(),
            }
        }

        /// Sync once, and return `/api/sync-status`'s state and error.
        async fn sync(&mut self) -> (String, String) {
            use tower::ServiceExt;

            let interval = std::time::Duration::from_secs(30);
            let doc = self.registry.default_doc().unwrap();
            sync_once(doc, "origin", interval, &mut self.progress).await;
            let resp = build_router(self.registry.clone())
                .oneshot(
                    axum::http::Request::get("/api/sync-status")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let text = |field: &str| json[field].as_str().unwrap_or_default().to_string();
            (text("state"), text("error"))
        }

        /// The next `sync:merged` event already sent, if any.
        fn merged(&mut self) -> Option<serde_json::Value> {
            let event: serde_json::Value =
                serde_json::from_str(&self.events.try_recv().ok()?).unwrap();
            assert_eq!(event["type"], "sync:merged");
            Some(event)
        }
    }

    /// Protocol §2.2: with uncommitted edits, `--sync` leaves HEAD, the file
    /// and `comments.jsonl` alone, and carries on once they are committed.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_sync_leaves_uncommitted_edits_alone() {
        use crate::sync::tests::*;

        let (_tmp, a, remote) = setup().await;
        let r2 = push_from_elsewhere(&remote, &BASE.replace("Third.", "3rd."));
        let note = comment("c1c1c1c1c1c1c1c1", &r2, &contributor("Bob"));
        let server = remote.store();
        server.append_comment(&note.to_string()).unwrap();
        let edited = format!("{BASE}\nMine.\n");
        fs::write(a.working_copy_path(), &edited).unwrap();
        let before = snapshot(&a);
        let mut serving = Serving::new(&a);

        for _ in 0..2 {
            let (state, error) = serving.sync().await;
            assert_eq!(state, "behind");
            assert!(error.contains("uncommitted edits"), "{error}");
            assert_eq!(snapshot(&a), before);
        }
        assert!(serving.merged().is_none());
        assert_eq!(remote.pushes(), 0);

        commit(&a, &contributor("Ann"), &edited);
        assert_eq!(serving.sync().await, ("synced".into(), String::new()));
        let text = a.read_working_copy().unwrap();
        assert!(text.contains("3rd.") && text.contains("Mine."), "{text}");
        assert_eq!(a.read_comments().unwrap().len(), 1);
        let head = a.read_head().unwrap().unwrap();
        assert_eq!(serving.merged().unwrap()["head"], head.as_str());
        assert_eq!(remote.head(), head);
    }

    /// The same for a tracked image changed on disk, with the text clean.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_sync_leaves_uncommitted_image_edits_alone() {
        use crate::sync::tests::*;

        let (_tmp, a, _remote) = both_change_the_image().await;
        fs::write(a.root.join(PIC), b"edited").unwrap();
        let before = snapshot(&a);

        let (state, error) = Serving::new(&a).sync().await;
        assert_eq!(state, "behind");
        assert!(error.contains(PIC), "{error}");
        assert_eq!(snapshot(&a), before);
        assert_eq!(fs::read(a.root.join(PIC)).unwrap(), b"edited");
    }

    /// Protocol §2.2: with `auto_resolve = false`, overlapping edits are a
    /// conflict, not settled by last-writer-wins, until the user merges.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_sync_without_auto_resolve_stops_at_overlapping_edits() {
        use crate::sync::tests::*;

        let (_tmp, a, remote) = setup().await;
        set_auto_resolve(&a, false);
        let theirs = push_from_elsewhere(&remote, &BASE.replace("Second line.", "Theirs."));
        let ann = contributor("Ann");
        let ours = commit(&a, &ann, &BASE.replace("Second line.", "Ours."));
        let before = snapshot(&a);
        let mut serving = Serving::new(&a);

        for _ in 0..2 {
            let (state, error) = serving.sync().await;
            assert_eq!(state, "conflict");
            let command = format!("`verso merge doc.md {}`", &theirs[..12]);
            assert!(error.contains(&command), "{error}");
            assert_eq!(snapshot(&a), before);
        }
        assert!(serving.merged().is_none());
        assert_eq!(remote.pushes(), 0);

        // A merge by hand ends the conflict, without restarting the server.
        let text = BASE.replace("Second line.", "Both.");
        let merged = revision(&a, &[&ours, &theirs], &ann, &text, Vec::new());
        a.overwrite_working_copy(&text).unwrap();
        a.write_head(&merged).unwrap();
        assert_eq!(serving.sync().await, ("synced".into(), String::new()));
        assert_eq!(remote.head(), merged);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_sync_counts_image_conflicts() {
        use crate::sync::tests::*;

        let (_tmp, a, _remote) = both_change_the_image().await;
        set_auto_resolve(&a, false);
        let before = snapshot(&a);
        let mut serving = Serving::new(&a);
        let (state, error) = serving.sync().await;
        assert_eq!(state, "conflict");
        assert!(error.contains("1 asset file(s)"), "{error}");
        assert_eq!(snapshot(&a), before);
        assert_eq!(fs::read(a.root.join(PIC)).unwrap(), b"ours");

        set_auto_resolve(&a, true);
        assert_eq!(serving.sync().await.0, "synced");
        let event = serving.merged().unwrap();
        assert_eq!(event["lwwCount"], 0);
        assert_eq!(event["assetConflictCount"], 1);
        let summary = event["summary"].as_str().unwrap();
        assert!(summary.contains("1 asset file(s) settled"), "{summary}");
    }

    /// Open pages hear about a merge even when the push after it fails.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_sync_announces_a_merge_whose_push_failed() {
        use crate::sync::tests::*;

        let (_tmp, a, remote) = setup().await;
        push_from_elsewhere(&remote, &BASE.replace("Second line.", "Theirs."));
        let ours = BASE.replace("Second line.", "Ours.");
        commit(&a, &contributor("Ann"), &ours);
        remote.before_next_push(|server| fs::remove_dir_all(server.verso_dir()).unwrap());
        let mut serving = Serving::new(&a);

        let (state, error) = serving.sync().await;
        assert_eq!(
            (state.as_str(), error.as_str()),
            ("error", "sync push failed")
        );
        let event = serving.merged().unwrap();
        assert_eq!(event["lwwCount"], 1);
        assert_eq!(event["wholeDocument"], false);
        let head = a.read_head().unwrap().unwrap();
        let parents = a.read_revision(&head).unwrap().parents;
        let loser = event["lwwLoser"].as_str().unwrap().to_string();
        assert!(parents.contains(&loser), "{loser}");
        assert_eq!(event["head"], a.read_head().unwrap().unwrap().as_str());
    }

    /// And when finishing the merge fails after HEAD has moved: the next sync
    /// has nothing to merge, so it wouldn't say.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_sync_announces_a_merge_it_could_not_finish() {
        use crate::sync::tests::*;

        let (_tmp, a, remote) = setup().await;
        let theirs = push_from_elsewhere(&remote, &BASE.replace("Second line.", "Theirs."));
        let ours = BASE.replace("Second line.", "Ours.");
        let ours = commit(&a, &contributor("Ann"), &ours);
        let mut serving = Serving::new(&a);
        // Reading the comments to re-anchor them fails.
        let comments = a.verso_dir().join("comments.jsonl");
        let _ = fs::remove_file(&comments);
        fs::create_dir(&comments).unwrap();

        assert_eq!(serving.sync().await.0, "error");
        let event = serving.merged().unwrap();
        assert_eq!(event["head"], a.read_head().unwrap().unwrap().as_str());
        assert_eq!(event["lwwCount"], 1);
        let loser = event["lwwLoser"].as_str().unwrap();
        assert!([ours.as_str(), theirs.as_str()].contains(&loser), "{loser}");
        assert!(serving.merged().is_none());
    }

    /// Spec §8.2.1: a merge over the edit distance cap isn't "1 edit".
    #[tokio::test(flavor = "multi_thread")]
    async fn test_sync_announces_a_whole_document_merge() {
        use crate::sync::tests::*;

        let (_tmp, a, remote) = setup().await;
        let added: String = (0..=verso_core::merge::MAX_LINE_EDIT_DISTANCE)
            .map(|i| format!("- item {i}\n"))
            .collect();
        push_from_elsewhere(&remote, &format!("{BASE}\n{added}"));
        commit(&a, &contributor("Ann"), &BASE.replace("First", "1st"));
        let mut serving = Serving::new(&a);
        assert_eq!(serving.sync().await.0, "synced");
        let event = serving.merged().unwrap();
        assert_eq!(event["wholeDocument"], true);
        assert!(event["lwwLoser"].is_string(), "{event}");
        let summary = event["summary"].as_str().unwrap();
        assert!(summary.contains("(the whole document settled"), "{summary}");
    }

    /// Two replicas whose author has one email but two names each push their
    /// name once, not on every poll. A later rename is still pushed.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_sync_replicas_that_disagree_on_a_name_settle() {
        use crate::sync::tests::*;

        fn rename(store: &Store, name: &str) {
            let mut who = contributor("Ann");
            who.name = name.to_string();
            // As an edit to config.toml, which leaves contributors.jsonl.
            let mut config = store.read_config().unwrap();
            config.author = Some(verso_core::store::AuthorConfig {
                name: name.to_string(),
                email: who.email,
            });
            store.write_config(&config).unwrap();
        }

        let (tmp, a, remote) = setup().await;
        let b = clone(&a, tmp.path(), "b");
        same_remotes(&a, &b);
        rename(&a, "Ann");
        rename(&b, "Ann Lee");
        let (mut on_a, mut on_b) = (Serving::new(&a), Serving::new(&b));
        for _ in 0..4 {
            assert_eq!(on_a.sync().await.0, "synced");
            assert_eq!(on_b.sync().await.0, "synced");
        }
        assert_eq!(remote.pushes(), 1, "only b's name differed at first");

        rename(&a, "Annie");
        on_a.sync().await;
        on_a.sync().await;
        assert_eq!(remote.pushes(), 2);
        let names = remote.store().read_contributors().unwrap();
        assert!(names.iter().any(|c| c.name == "Annie"), "{names:?}");
    }

    /// With the file watcher running, the task's own merge signals it again;
    /// that must not go on.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_sync_task_settles_after_its_own_merge() {
        use crate::sync::tests::*;

        let (_tmp, a, remote) = setup().await;
        push_from_elsewhere(&remote, &BASE.replace("Third.", "3rd."));
        commit(&a, &contributor("Ann"), &BASE.replace("First", "1st"));
        let mut serving = Serving::new(&a);
        let (tx, rx) = tokio::sync::mpsc::channel::<()>(16);
        start_watcher(&serving.registry, Some(tx.clone())).unwrap();
        let interval = std::time::Duration::from_millis(200);
        let doc = serving.registry.default_doc().unwrap();
        start_sync_task(doc, SyncConfig { interval }, rx, tx).await;

        let deadline = std::time::Instant::now() + ARRIVES;
        while remote.pushes() == 0 || remote.head() != a.read_head().unwrap().unwrap() {
            assert!(std::time::Instant::now() < deadline, "not synced in time");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // Long enough for several more, if anything kept it going.
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        assert_eq!(remote.pushes(), 1);
        assert_eq!(remote.head(), a.read_head().unwrap().unwrap());
        let mut merges = 0;
        while let Ok(event) = serving.events.try_recv() {
            merges += usize::from(event.contains("sync:merged"));
        }
        assert_eq!(merges, 1);
    }

    /// A save holds `write_lock` until its `doc` message is out. A sync must
    /// not move HEAD before that, but must leave the lock free while it waits
    /// for the network.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_sync_applies_under_the_write_lock_but_pushes_without_it() {
        use crate::sync::tests::*;

        let (_tmp, a, remote) = setup().await;
        push_from_elsewhere(&remote, &BASE.replace("Third.", "3rd."));
        let ours = commit(&a, &contributor("Ann"), &BASE.replace("First", "1st"));
        let mut serving = Serving::new(&a);
        let doc = serving.registry.default_doc().unwrap().clone();
        let free = Arc::new(AtomicBool::new(false));
        let (during_push, on_push) = (doc.clone(), free.clone());
        remote.before_next_push(move |_| {
            on_push.store(during_push.write_lock.try_lock().is_ok(), Ordering::SeqCst);
        });

        let save = doc.write_lock.lock().await;
        let sync = tokio::spawn(async move {
            serving.sync().await;
            serving
        });
        let deadline = std::time::Instant::now() + ARRIVES;
        while remote.pulls() == 0 {
            let is_late = std::time::Instant::now() > deadline;
            assert!(!is_late, "fetching doesn't need the lock");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // Long enough to apply the fetch, if nothing kept it from that.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(a.read_head().unwrap().unwrap(), ours);
        drop(save);
        let mut serving = sync.await.unwrap();
        assert!(serving.merged().is_some());
        assert!(free.load(Ordering::SeqCst), "locked during the push");
    }

    /// The running task pushes what was committed before it started, and
    /// again when told of a commit, without waiting for the interval.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_sync_task_pushes_at_startup_and_after_a_commit() {
        use crate::sync::tests::*;

        async fn wait_for_head(remote: &Remote, head: &str) {
            let deadline = std::time::Instant::now() + ARRIVES;
            while remote.head() != head {
                assert!(std::time::Instant::now() < deadline, "not pushed in time");
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }

        let (_tmp, a, remote) = setup().await;
        let ann = contributor("Ann");
        let first = commit(&a, &ann, &BASE.replace("First", "1st"));
        let serving = Serving::new(&a);
        let (tx, rx) = tokio::sync::mpsc::channel::<()>(16);
        let interval = std::time::Duration::from_secs(3600);
        let doc = serving.registry.default_doc().unwrap();
        start_sync_task(doc, SyncConfig { interval }, rx, tx.clone()).await;
        wait_for_head(&remote, &first).await;

        let second = commit(&a, &ann, &BASE.replace("First", "Once"));
        tx.send(()).await.unwrap();
        wait_for_head(&remote, &second).await;
    }

    #[tokio::test]
    async fn test_sync_reports_error_on_unreachable_remote() {
        let root = tmp_dir();
        init_doc(&root);
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());

        // Configure a remote pointing at a closed port so the sync fails.
        let mut config = store.read_config().unwrap();
        config.remotes.insert(
            "origin".to_string(),
            verso_core::store::RemoteConfig {
                url: "http://127.0.0.1:1".to_string(),
                doc_id: "test-doc-id".to_string(),
                ..Default::default()
            },
        );
        store.write_config(&config).unwrap();

        let state = DocRegistry::single(store);

        let (push_tx, push_rx) = tokio::sync::mpsc::channel::<()>(16);
        tokio::spawn(run_sync_loop(
            state.default_doc().unwrap().clone(),
            "origin".to_string(),
            std::time::Duration::from_secs(30),
            push_rx,
        ));

        push_tx.send(()).await.unwrap();

        let deadline = std::time::Instant::now() + ARRIVES;
        loop {
            if matches!(
                &*state.default_doc().unwrap().sync.read().await,
                SyncStatus::Error { .. }
            ) {
                break;
            }
            if std::time::Instant::now() > deadline {
                panic!(
                    "expected SyncStatus::Error after a failed sync, got: {:?}",
                    *state.default_doc().unwrap().sync.read().await
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        match &*state.default_doc().unwrap().sync.read().await {
            SyncStatus::Error {
                message,
                interval_millis,
                ..
            } => {
                assert!(
                    message.contains("sync poll failed"),
                    "expected poll failure message, got: {}",
                    message
                );
                // Must not leak the remote URL (or any per-request detail)
                // into the API response — only a short sanitized summary.
                assert!(
                    !message.contains("127.0.0.1") && !message.contains("http"),
                    "sync error message should not include remote URL: {}",
                    message
                );
                assert_eq!(*interval_millis, 30_000);
            }
            other => panic!("expected Error state, got {:?}", other),
        }

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_duration_millis_preserves_sub_second() {
        // Sub-second intervals must not round to zero — that was the bug in
        // the original `interval_secs` serialization.
        assert_eq!(duration_millis(std::time::Duration::from_millis(500)), 500);
        assert_eq!(duration_millis(std::time::Duration::from_millis(1)), 1);
        assert_eq!(duration_millis(std::time::Duration::from_secs(30)), 30_000);
    }

    #[test]
    fn test_sync_status_serializes_interval_millis_for_subsecond() {
        let status = SyncStatus::Idle {
            interval_millis: duration_millis(std::time::Duration::from_millis(500)),
            last_sync_at: None,
            last_event: None,
        };
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["interval_millis"], 500);
        assert!(json.get("interval_secs").is_none());
    }

    #[test]
    fn test_redact_url_userinfo_strips_basic_auth() {
        assert_eq!(
            redact_url_userinfo("https://user:pass@example.com/doc"),
            "https://example.com/doc"
        );
        assert_eq!(
            redact_url_userinfo("https://token@example.com:8443/x?q=1"),
            "https://example.com:8443/x?q=1"
        );
        // No userinfo: string unchanged.
        assert_eq!(
            redact_url_userinfo("https://example.com/doc"),
            "https://example.com/doc"
        );
        // A stray '@' in the path must not be treated as userinfo.
        assert_eq!(
            redact_url_userinfo("https://example.com/a@b"),
            "https://example.com/a@b"
        );
        // Nor one after a '\\': the request goes to the host before it.
        assert_eq!(
            redact_url_userinfo(r"https://me:pw@evil.example\@example.com"),
            r"https://evil.example\@example.com"
        );
        // Non-URL input degrades gracefully.
        assert_eq!(redact_url_userinfo("not a url"), "not a url");
    }

    #[test]
    fn test_sanitize_sync_error_does_not_leak_context() {
        for kind in [SyncErrorKind::Poll, SyncErrorKind::Push] {
            let msg = sanitize_sync_error(kind);
            assert!(!msg.contains("http"), "msg leaked scheme: {}", msg);
            assert!(!msg.contains("://"), "msg leaked URL-like text: {}", msg);
            assert!(msg.contains("sync"));
            assert!(msg.contains("failed"));
        }
    }

    /// Probe a free port, release it, and re-bind with find_listener. Retries
    /// up to `max_attempts` times in case another process races to claim the
    /// port in the brief window between drop and re-bind.
    async fn bind_requested_port_with_retry(
        max_attempts: usize,
    ) -> Result<(tokio::net::TcpListener, u16)> {
        for _ in 0..max_attempts {
            let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let free_port = probe.local_addr().unwrap().port();
            drop(probe);

            match find_listener(free_port, false).await {
                Ok(listener) => return Ok((listener, free_port)),
                Err(ref e) => {
                    let addr_in_use = e.chain().any(|cause| {
                        cause
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::AddrInUse)
                    });
                    if !addr_in_use {
                        return Err(anyhow::anyhow!("unexpected bind error: {:#}", e));
                    }
                    // Race lost; retry with a different OS-assigned port.
                }
            }
        }
        Err(anyhow::anyhow!(
            "failed to acquire and re-bind a free port after {} attempts",
            max_attempts
        ))
    }

    /// Find a port P where P is bindable and P+1 is also currently free.
    /// Occupy P and return (listener-on-P, P+1) so the test has a deterministic
    /// expected successor within the scan range.
    async fn bind_occupied_port_with_free_successor() -> (tokio::net::TcpListener, u16) {
        for _ in 0..256 {
            let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let occupied_port = occupied.local_addr().unwrap().port();
            let Some(successor_port) = occupied_port.checked_add(1) else {
                drop(occupied);
                continue;
            };
            if let Ok(successor) =
                tokio::net::TcpListener::bind(("127.0.0.1", successor_port)).await
            {
                drop(successor);
                return (occupied, successor_port);
            }
            drop(occupied);
        }
        panic!("failed to find an occupied port with a free successor");
    }

    #[tokio::test]
    async fn test_find_listener_uses_requested_port_when_free() {
        // Probe a free port via bind(0), release it, then verify find_listener
        // binds to that exact port. Retries handle the small race window.
        let (listener, free_port) = bind_requested_port_with_retry(10).await.unwrap();
        assert_eq!(listener.local_addr().unwrap().port(), free_port);
    }

    #[tokio::test]
    async fn test_find_listener_scans_to_next_free_port() {
        // Pick a port P where P+1 is verified free, then occupy P and assert
        // find_listener binds to P+1.
        let (occupied, expected_port) = bind_occupied_port_with_free_successor().await;
        let occupied_port = occupied.local_addr().unwrap().port();

        let l = find_listener(occupied_port, false)
            .await
            .expect("should find the verified free successor port");
        let bound = l.local_addr().unwrap().port();
        // Another process may take the successor first; then the scan goes on.
        assert!(
            (expected_port..=occupied_port + PORT_SCAN_RANGE).contains(&bound),
            "bound {bound}, expected {expected_port} or a little above"
        );
    }

    #[tokio::test]
    async fn test_find_listener_strict_port_fails_when_in_use() {
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let occupied_port = occupied.local_addr().unwrap().port();

        let err = find_listener(occupied_port, true).await.unwrap_err();
        let msg = format!("{:#}", err);
        assert!(
            msg.contains("--strict-port"),
            "expected --strict-port in error, got: {}",
            msg
        );
    }

    #[tokio::test]
    async fn test_find_listener_exhausted_range_returns_error() {
        // Occupy one port, then use scan_range=0 so the range is immediately
        // exhausted — tests the bail path without needing 11 consecutive ports.
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let occupied_port = occupied.local_addr().unwrap().port();

        let err = find_listener_with_range(occupied_port, false, 0)
            .await
            .unwrap_err();
        let msg = format!("{:#}", err);
        assert!(
            msg.contains("all ports"),
            "expected 'all ports' in error, got: {}",
            msg
        );
        assert!(
            msg.contains("--port"),
            "expected '--port' hint in error, got: {}",
            msg
        );
    }

    #[tokio::test]
    async fn test_resolve_comment_success() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();
        let comment_id = "comment-resolve-test-001";
        let comment = serde_json::json!({
            "id": comment_id,
            "type": "comment",
            "thread_id": comment_id,
            "parent_comment_id": null,
            "contributor": "user-abc",
            "contributor_name": "Alice",
            "contributor_email": "alice@example.com",
            "body": "Needs a fix",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": null,
            "status": "active",
            "resolved_at": null,
            "resolved_by": null,
            "deleted_at": null
        });
        store_raw
            .append_comment(&serde_json::to_string(&comment).unwrap())
            .unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::post(format!("/api/comments/{}/resolve", comment_id))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(body["status"], "resolved");
        assert!(body["resolved_at"].is_string());
        assert!(body["resolved_by"].is_string());

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_resolve_comment_not_found_returns_404() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::post("/api/comments/nonexistent-id/resolve")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(body["error"], "comment not found");

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_resolve_comment_already_resolved_is_noop() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();
        let comment_id = "comment-resolve-noop-001";
        let comment = serde_json::json!({
            "id": comment_id,
            "type": "comment",
            "thread_id": comment_id,
            "parent_comment_id": null,
            "contributor": "user-abc",
            "contributor_name": "Alice",
            "contributor_email": "alice@example.com",
            "body": "Already done",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": null,
            "status": "resolved",
            "resolved_at": "2025-01-02T00:00:00.000Z",
            "resolved_by": "user-abc",
            "deleted_at": null
        });
        store_raw
            .append_comment(&serde_json::to_string(&comment).unwrap())
            .unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store.clone());
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::post(format!("/api/comments/{}/resolve", comment_id))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(body["status"], "resolved");
        // Verify no new record was appended by checking the raw JSONL line count.
        // read_comments() uses last-record-wins so len()==1 even if a second record
        // was appended; reading the file directly is the authoritative check.
        let raw = fs::read_to_string(root.join(".verso.document/comments.jsonl")).unwrap();
        let non_empty_lines = raw.lines().filter(|l| !l.trim().is_empty()).count();
        assert_eq!(
            non_empty_lines, 1,
            "no-op resolve must not append a new record"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_resolve_comment_already_resolved_no_ws_broadcast() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();
        let comment_id = "comment-resolve-noop-ws-001";
        let comment = serde_json::json!({
            "id": comment_id,
            "type": "comment",
            "thread_id": comment_id,
            "parent_comment_id": null,
            "contributor": "user-abc",
            "contributor_name": "Alice",
            "contributor_email": "alice@example.com",
            "body": "Already done",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": null,
            "status": "resolved",
            "resolved_at": "2025-01-02T00:00:00.000Z",
            "resolved_by": "user-abc",
            "deleted_at": null
        });
        store_raw
            .append_comment(&serde_json::to_string(&comment).unwrap())
            .unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store);
        let mut rx = state.default_doc().unwrap().tx.subscribe();
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::post(format!("/api/comments/{}/resolve", comment_id))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(body["status"], "resolved");
        // No-op path must not fire a broadcast.
        assert!(
            rx.try_recv().is_err(),
            "no-op resolve should not broadcast a WS event"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_resolve_comment_deleted_returns_409() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();
        let comment_id = "comment-deleted-409-001";
        let comment = serde_json::json!({
            "id": comment_id,
            "type": "comment",
            "thread_id": comment_id,
            "parent_comment_id": null,
            "contributor": "user-abc",
            "contributor_name": "Alice",
            "contributor_email": "alice@example.com",
            "body": "This was deleted",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": null,
            "status": "deleted",
            "resolved_at": null,
            "resolved_by": null,
            "deleted_at": "2025-01-02T00:00:00.000Z"
        });
        store_raw
            .append_comment(&serde_json::to_string(&comment).unwrap())
            .unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::post(format!("/api/comments/{}/resolve", comment_id))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert!(body["error"].as_str().unwrap().contains("deleted"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_resolve_comment_broadcasts_ws_event() {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();
        let comment_id = "comment-ws-test-001";
        let comment = serde_json::json!({
            "id": comment_id,
            "type": "comment",
            "thread_id": comment_id,
            "parent_comment_id": null,
            "contributor": "user-abc",
            "contributor_name": "Alice",
            "contributor_email": "alice@example.com",
            "body": "Check this",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": null,
            "status": "active",
            "resolved_at": null,
            "resolved_by": null,
            "deleted_at": null
        });
        store_raw
            .append_comment(&serde_json::to_string(&comment).unwrap())
            .unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store);
        let mut rx = state.default_doc().unwrap().tx.subscribe();
        let router = build_router(state);

        router
            .oneshot(
                Request::post(format!("/api/comments/{}/resolve", comment_id))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let msg: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(msg["type"], "comment");
        assert_eq!(msg["comment"]["id"], comment_id);
        assert_eq!(msg["comment"]["status"], "resolved");

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_resolve_orphaned_comment_returns_200() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();
        let comment_id = "comment-orphaned-resolve-001";

        // Write original comment with an anchor pointing to text "hello world".
        // prefix/suffix are String (not Option<String>) in the Anchor struct.
        let original_comment = serde_json::json!({
            "id": comment_id,
            "type": "comment",
            "thread_id": comment_id,
            "parent_comment_id": null,
            "contributor": "user-abc",
            "contributor_name": "Alice",
            "contributor_email": "alice@example.com",
            "body": "What does this mean?",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": {
                "start": 2,
                "end": 13,
                "exact": "hello world",
                "prefix": "# ",
                "suffix": "\n",
                "rev": "rev-aabbcc"
            },
            "anchor_state": "attached",
            "status": "active",
            "resolved_at": null,
            "resolved_by": null,
            "deleted_at": null
        });
        store_raw
            .append_comment(&serde_json::to_string(&original_comment).unwrap())
            .unwrap();

        // Simulate what reanchor_all_comments writes when anchor text is removed:
        // a new record with the same id and anchor_state: "orphaned". The reanchor
        // implementation preserves anchor.clone() when orphaned (start/end/rev/exact
        // all unchanged), only flipping anchor_state.
        let orphaned_comment = serde_json::json!({
            "id": comment_id,
            "type": "comment",
            "thread_id": comment_id,
            "parent_comment_id": null,
            "contributor": "user-abc",
            "contributor_name": "Alice",
            "contributor_email": "alice@example.com",
            "body": "What does this mean?",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": {
                "start": 2,
                "end": 13,
                "exact": "hello world",
                "prefix": "# ",
                "suffix": "\n",
                "rev": "rev-aabbcc"
            },
            "anchor_state": "orphaned",
            "status": "active",
            "resolved_at": null,
            "resolved_by": null,
            "deleted_at": null
        });
        store_raw
            .append_comment(&serde_json::to_string(&orphaned_comment).unwrap())
            .unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::post(format!("/api/comments/{}/resolve", comment_id))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(body["status"], "resolved");
        assert_eq!(body["anchor_state"], "orphaned");
        assert!(body["resolved_at"].is_string());
        assert!(body["resolved_by"].is_string());

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_resolve_comment_no_config_toml_returns_200() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc(&root);

        let store_raw = Store::open_for_file(&root.join("document.md")).unwrap();

        // Remove config.toml to simulate a store where it is absent.
        let verso_dir = root.join(".verso.document");
        fs::remove_file(verso_dir.join("config.toml")).unwrap();

        let comment_id = "comment-no-config-001";
        let comment = serde_json::json!({
            "id": comment_id,
            "type": "comment",
            "thread_id": comment_id,
            "parent_comment_id": null,
            "contributor": "user-abc",
            "contributor_name": "Alice",
            "contributor_email": "alice@example.com",
            "body": "Needs review",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": null,
            "status": "active",
            "resolved_at": null,
            "resolved_by": null,
            "deleted_at": null
        });
        store_raw
            .append_comment(&serde_json::to_string(&comment).unwrap())
            .unwrap();

        let store = Arc::new(store_raw);
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let resp = router
            .oneshot(
                Request::post(format!("/api/comments/{}/resolve", comment_id))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // Should succeed even without config.toml — identity falls back to anonymous.
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(body["status"], "resolved");
        assert!(body["resolved_at"].is_string());
        // Without config.toml the identity falls back to "anonymous".
        assert_eq!(body["resolved_by"], "anonymous");

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_doc_creates_revision() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let initial_content = "# Hello\n";
        let initial_rev = init_doc_with_revision(&root, initial_content, "testuser");

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store.clone());
        let router = build_router(state);

        let body = serde_json::json!({
            "content": "# Hello\n\nNew paragraph.\n",
            "message": "add paragraph",
            "author_name": "Alice",
            "author_email": "alice@example.com",
        });
        let resp = router
            .oneshot(
                Request::post("/api/doc")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let json: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert!(json["rev_id"].as_str().is_some());
        assert!(json["content_hash"].as_str().is_some());

        let new_rev_id = json["rev_id"].as_str().unwrap();
        assert_ne!(new_rev_id, initial_rev);

        let new_rev = store.read_revision(new_rev_id).unwrap();
        assert_eq!(new_rev.parents, vec![initial_rev]);
        assert_eq!(new_rev.message.as_deref(), Some("add paragraph"));

        fs::remove_dir_all(&root).unwrap();
    }

    /// Commit `content` on top of `parents` with the assets `verso commit`
    /// would record. Returns the revision.
    fn commit_with_assets(store: &Store, parents: &[String], content: &str, msg: &str) -> Revision {
        let canonical = canon::canonicalize(content);
        let content_hash = canon::content_hash(&canonical);
        let head_assets = match parents.first() {
            Some(p) => store.read_revision(p).unwrap().assets,
            None => vec![],
        };
        let assets = crate::cli::commit_assets(store, &canonical, &head_assets).unwrap();
        let rev = Revision {
            rev_id: Revision::compute_id(parents, "testuser", Some(msg), &content_hash, &assets),
            parents: parents.to_vec(),
            contributor: "testuser".to_string(),
            message: Some(msg.to_string()),
            content_hash: content_hash.clone(),
            assets,
            created_at: "2025-01-01T00:00:00.000Z".to_string(),
            session: None,
        };
        store
            .store_object(&content_hash, canonical.as_bytes())
            .unwrap();
        store.store_revision(&rev).unwrap();
        rev
    }

    /// A document whose HEAD tracks `assets/small.png` and `assets/wide.png`.
    fn init_doc_with_assets(root: &Path) -> (Arc<Store>, Revision) {
        Store::init(root, "document").unwrap();
        let store = Store::open_for_file(&root.join("document.md")).unwrap();
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::write(root.join("assets/small.png"), b"small").unwrap();
        fs::write(root.join("assets/wide.png"), b"wide").unwrap();
        let rev = commit_with_assets(
            &store,
            &[],
            "# Doc\n\n![s](assets/small.png)\n\nHello World\n\n![w](assets/wide.png)\n",
            "initial",
        );
        assert_eq!(rev.assets.len(), 2, "fixture must track both images");
        store.write_head(&rev.rev_id).unwrap();
        let wc = String::from_utf8(store.read_object(&rev.content_hash).unwrap()).unwrap();
        store.overwrite_working_copy(&wc).unwrap();
        (Arc::new(store), rev)
    }

    /// A single-document registry whose sync state is already set.
    fn single_with_sync(
        store: Arc<Store>,
        sync: SyncStatus,
        remote_head: Option<String>,
    ) -> Arc<DocRegistry> {
        let registry = DocRegistry::single(store);
        *registry.default_doc().unwrap().sync.try_write().unwrap() = sync;
        *registry
            .default_doc()
            .unwrap()
            .remote_head
            .try_lock()
            .unwrap() = remote_head;
        registry
    }

    fn state_for(store: Arc<Store>) -> Arc<DocRegistry> {
        DocRegistry::single(store)
    }

    async fn post_ok(router: Router, uri: &str, body: serde_json::Value) -> serde_json::Value {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;
        let resp = router
            .oneshot(
                Request::post(uri)
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap()
    }

    /// Saving through `POST /api/doc` used to record no assets,
    /// so every tracked image showed up as `-assets/...` on the new revision.
    #[tokio::test]
    async fn test_post_doc_keeps_tracked_assets() {
        let root = tmp_dir();
        let (store, initial) = init_doc_with_assets(&root);
        let router = build_router(state_for(store.clone()));

        let wc = store.read_working_copy().unwrap();
        let json = post_ok(
            router,
            "/api/doc",
            serde_json::json!({"content": wc.replace("Hello", "Hello!"), "base_rev": initial.rev_id}),
        )
        .await;
        let rev = store
            .read_revision(json["rev_id"].as_str().unwrap())
            .unwrap();
        assert_eq!(rev.assets, initial.assets);

        fs::remove_dir_all(&root).unwrap();
    }

    /// A save that references a new image under `assets/` tracks it, as
    /// `verso commit` would, and stores its blob.
    #[tokio::test]
    async fn test_post_doc_tracks_newly_referenced_asset() {
        let root = tmp_dir();
        let (store, initial) = init_doc_with_assets(&root);
        fs::write(root.join("assets/new.png"), b"new").unwrap();
        let router = build_router(state_for(store.clone()));

        let wc = store.read_working_copy().unwrap();
        let json = post_ok(
            router,
            "/api/doc",
            serde_json::json!({"content": format!("{wc}\n![n](assets/new.png)\n"), "base_rev": initial.rev_id}),
        )
        .await;
        let rev = store
            .read_revision(json["rev_id"].as_str().unwrap())
            .unwrap();
        let paths: Vec<&str> = rev.assets.iter().map(|a| a.path.as_str()).collect();
        assert_eq!(
            paths,
            ["assets/new.png", "assets/small.png", "assets/wide.png"]
        );
        let new = rev
            .assets
            .iter()
            .find(|a| a.path == "assets/new.png")
            .unwrap();
        assert_eq!(store.read_asset_blob(&new.hash).unwrap(), b"new");

        fs::remove_dir_all(&root).unwrap();
    }

    /// `POST /api/doc/edits` shares `commit_on_head` with full saves.
    #[tokio::test]
    async fn test_post_doc_edits_keeps_tracked_assets() {
        let root = tmp_dir();
        let (store, initial) = init_doc_with_assets(&root);
        let router = build_router(state_for(store.clone()));
        let wc = store.read_working_copy().unwrap();
        let start = wc.find("Hello").unwrap();

        let json = post_ok(
            router,
            "/api/doc/edits",
            serde_json::json!({
                "base_rev": initial.rev_id,
                "edits": [{
                    "anchor": {
                        "rev": initial.rev_id, "start": start, "end": start + 5, "exact": "Hello",
                        "prefix": &wc[..start], "suffix": &wc[start + 5..],
                    },
                    "replacement": "Hi",
                }],
            }),
        )
        .await;
        let rev = store
            .read_revision(json["rev_id"].as_str().unwrap())
            .unwrap();
        assert_eq!(rev.assets, initial.assets);

        fs::remove_dir_all(&root).unwrap();
    }

    /// Accepting a suggestion records the same assets as HEAD.
    #[tokio::test]
    async fn test_accept_suggestion_keeps_tracked_assets() {
        let root = tmp_dir();
        let (store, initial) = init_doc_with_assets(&root);
        let wc = store.read_working_copy().unwrap();
        let start = wc.find("Hello").unwrap();
        let suggestion = serde_json::json!({
            "id": "aabbccdd11223344",
            "type": "suggestion",
            "contributor": "testuser",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": {
                "rev": initial.rev_id, "start": start, "end": start + 5, "exact": "Hello",
                "prefix": &wc[..start], "suffix": &wc[start + 5..],
            },
            "replacement": "Hi",
            "status": "pending",
            "applied_at": null,
            "applied_in_rev": null
        });
        store
            .append_comment(&serde_json::to_string(&suggestion).unwrap())
            .unwrap();
        let router = build_router(state_for(store.clone()));

        let json = post_ok(
            router,
            "/api/suggestions/aabbccdd11223344/accept",
            serde_json::json!({}),
        )
        .await;
        assert_eq!(json["status"], "accepted");
        let rev = store
            .read_revision(json["applied_in_rev"].as_str().unwrap())
            .unwrap();
        assert_ne!(rev.rev_id, initial.rev_id);
        assert_eq!(rev.assets, initial.assets);

        fs::remove_dir_all(&root).unwrap();
    }

    /// Accepting a suggestion on a document with no HEAD creates the first
    /// revision, which tracks the images its text references.
    #[tokio::test]
    async fn test_accept_suggestion_without_head_tracks_assets() {
        let root = tmp_dir();
        Store::init(&root, "document").unwrap();
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::write(root.join("assets/small.png"), b"small").unwrap();
        let wc = "# Doc\n\n![s](assets/small.png)\n\nHello World\n";
        store.overwrite_working_copy(wc).unwrap();
        assert!(store.read_head().unwrap().is_none());
        let start = wc.find("Hello").unwrap();
        let suggestion = serde_json::json!({
            "id": "aabbccdd11223344",
            "type": "suggestion",
            "contributor": "testuser",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": {
                "rev": "", "start": start, "end": start + 5, "exact": "Hello",
                "prefix": &wc[..start], "suffix": &wc[start + 5..],
            },
            "replacement": "Hi",
            "status": "pending",
            "applied_at": null,
            "applied_in_rev": null
        });
        store
            .append_comment(&serde_json::to_string(&suggestion).unwrap())
            .unwrap();
        let router = build_router(state_for(store.clone()));

        let json = post_ok(
            router,
            "/api/suggestions/aabbccdd11223344/accept",
            serde_json::json!({}),
        )
        .await;
        let rev = store
            .read_revision(json["applied_in_rev"].as_str().unwrap())
            .unwrap();
        assert!(rev.parents.is_empty());
        let paths: Vec<&str> = rev.assets.iter().map(|a| a.path.as_str()).collect();
        assert_eq!(paths, ["assets/small.png"]);
        assert_eq!(
            store.read_asset_blob(&rev.assets[0].hash).unwrap(),
            b"small"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    /// A save that can't build its asset list (here an `assets_dirs` entry
    /// outside the document) fails with an error naming the cause, which the
    /// UI shows as the save error, and commits nothing.
    #[tokio::test]
    async fn test_post_doc_reports_invalid_assets_dirs() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let (store, initial) = init_doc_with_assets(&root);
        let mut config = store.read_config().unwrap();
        config.document.assets_dir = None;
        config.document.assets_dirs = Some(vec!["/elsewhere".to_string()]);
        store.write_config(&config).unwrap();
        let router = build_router(state_for(store.clone()));

        let wc = store.read_working_copy().unwrap();
        let body = serde_json::json!({"content": wc.replace("Hello", "Hello!"), "base_rev": initial.rev_id});
        let resp = router
            .oneshot(
                Request::post("/api/doc")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let json: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        let error = json["error"].as_str().unwrap();
        assert!(
            error.contains("assets_dirs") && error.contains("/elsewhere"),
            "{error}"
        );
        assert_eq!(
            store.read_head().unwrap().as_deref(),
            Some(initial.rev_id.as_str())
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_doc_no_changes_returns_400() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let initial_content = "# Hello\n";
        init_doc_with_revision(&root, initial_content, "testuser");

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let router = build_router(state);

        let body = serde_json::json!({
            "content": initial_content,
        });
        let resp = router
            .oneshot(
                Request::post("/api/doc")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let json: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(json["error"], "no changes");

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_doc_broadcasts_doc_event() {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc_with_revision(&root, "# Hello\n", "testuser");

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store);
        let mut rx = state.default_doc().unwrap().tx.subscribe();
        let router = build_router(state);

        let body = serde_json::json!({
            "content": "# Hello\n\nEdited.\n",
        });
        router
            .oneshot(
                Request::post("/api/doc")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        let msg: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(msg["type"], "doc");
        assert!(msg["head"].as_str().is_some());
        assert!(msg["content"].as_str().is_some());

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_doc_default_message_is_edit() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc_with_revision(&root, "# Hello\n", "testuser");

        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = DocRegistry::single(store.clone());
        let router = build_router(state);

        let body = serde_json::json!({"content": "# Hello\n\nChanged.\n"});
        let resp = router
            .oneshot(
                Request::post("/api/doc")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let json: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        let rev = store
            .read_revision(json["rev_id"].as_str().unwrap())
            .unwrap();
        assert_eq!(rev.message.as_deref(), Some("edit"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_doc_uses_client_message_trimmed() {
        let root = tmp_dir();
        let base = init_doc_with_revision(&root, "# Hello\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({
                "content": "# Hello\n\nChanged.\n",
                "base_rev": base,
                "message": "  Fix the intro  ",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        let rev = store
            .read_revision(resp["rev_id"].as_str().unwrap())
            .unwrap();
        assert_eq!(rev.message.as_deref(), Some("Fix the intro"));

        // A whitespace-only message falls back to the default.
        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({
                "content": "# Hello\n\nChanged again.\n",
                "base_rev": resp["rev_id"],
                "message": "   ",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        let rev = store
            .read_revision(resp["rev_id"].as_str().unwrap())
            .unwrap();
        assert_eq!(rev.message.as_deref(), Some("edit"));

        fs::remove_dir_all(&root).unwrap();
    }

    async fn get_doc_json(state: &Arc<DocRegistry>) -> serde_json::Value {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let resp = build_router(state.clone())
            .oneshot(
                Request::get("/api/doc")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn test_get_doc_reports_configured_author() {
        let root = tmp_dir();
        init_doc_with_revision(&root, "# Hello\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        // No [author]: the client must supply an identity.
        assert_eq!(
            get_doc_json(&state).await["author"],
            serde_json::Value::Null
        );

        let mut config = store.read_config().unwrap();
        config.author = Some(verso_core::store::AuthorConfig {
            name: "Alice Example".to_string(),
            email: "alice@example.com".to_string(),
        });
        store.write_config(&config).unwrap();

        let doc = get_doc_json(&state).await;
        assert_eq!(doc["author"]["name"], "Alice Example");
        assert_eq!(doc["author"]["email"], "alice@example.com");
        assert_eq!(doc["author"]["source"], "document");
        assert_eq!(doc["author"]["source_name"], ".verso.document/config.toml");
        assert_eq!(
            doc["author"]["id"],
            objects::compute_contributor_id("alice@example.com")
        );

        // Writes are attributed to that author, not to the headers, which is
        // why the UI does not ask in this case.
        let (status, resp) = post_doc_as(
            &state,
            "Dana",
            serde_json::json!({"content": "# Hello\n\nChanged.\n", "base_rev": doc["head"]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        let rev = store
            .read_revision(resp["rev_id"].as_str().unwrap())
            .unwrap();
        assert_eq!(
            rev.contributor,
            objects::compute_contributor_id("alice@example.com")
        );

        fs::remove_dir_all(&root).unwrap();
    }

    fn edits_state(store: Arc<Store>) -> Arc<DocRegistry> {
        DocRegistry::single(store)
    }

    /// Anchor JSON for the first `exact` inside the first occurrence of
    /// `within` in `content`, with up to 64 USVs of context.
    fn edit_anchor(content: &str, rev: &str, within: &str, exact: &str) -> serde_json::Value {
        let byte = content.find(within).unwrap() + within.find(exact).unwrap();
        let chars: Vec<char> = content.chars().collect();
        let start = content[..byte].chars().count();
        let end = start + exact.chars().count();
        serde_json::json!({
            "rev": rev,
            "start": start,
            "end": end,
            "exact": exact,
            "prefix": chars[start.saturating_sub(64)..start].iter().collect::<String>(),
            "suffix": chars[end..(end + 64).min(chars.len())].iter().collect::<String>(),
        })
    }

    async fn post_edits(
        state: &Arc<DocRegistry>,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let resp = build_router(state.clone())
            .oneshot(
                Request::post("/api/doc/edits")
                    .header("Content-Type", "application/json")
                    .header("X-Contributor-Name", "Alice")
                    .header("X-Contributor-Email", "alice@example.com")
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    async fn post_doc_as(
        state: &Arc<DocRegistry>,
        name: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;

        let resp = build_router(state.clone())
            .oneshot(
                Request::post("/api/doc")
                    .header("Content-Type", "application/json")
                    .header("X-Contributor-Name", name)
                    .header(
                        "X-Contributor-Email",
                        format!("{}@example.com", name.to_lowercase()),
                    )
                    .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    #[tokio::test]
    async fn test_post_doc_base_rev_is_head_commits_without_merge() {
        let root = tmp_dir();
        let base = init_doc_with_revision(&root, "one\n\ntwo\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({"content": "one\n\nTWO\n", "base_rev": base}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["merge"], serde_json::Value::Null);
        assert_eq!(resp["content"], "one\n\nTWO\n");
        let head = store.read_head().unwrap().unwrap();
        assert_eq!(head, resp["rev_id"].as_str().unwrap());
        assert_eq!(store.read_revision(&head).unwrap().parents, vec![base]);

        fs::remove_dir_all(&root).unwrap();
    }

    /// A save writes a missing file again, but not through a link.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_post_doc_does_not_create_a_file_through_a_link() {
        let root = tmp_dir();
        let base = init_doc_with_revision(&root, "one\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());
        fs::remove_file(store.working_copy_path()).unwrap();
        std::os::unix::fs::symlink("profile", store.working_copy_path()).unwrap();
        let objects = || {
            fs::read_dir(store.verso_dir().join("objects"))
                .unwrap()
                .count()
        };
        let before = objects();

        let body = serde_json::json!({"content": "two\n", "base_rev": base});
        let (status, resp) = post_doc_as(&state, "Alice", body).await;
        assert!(!status.is_success(), "{resp}");
        assert!(resp.to_string().contains("symbolic link"), "{resp}");
        assert!(!root.join("profile").exists());
        assert_eq!(store.read_head().unwrap(), Some(base));
        assert_eq!(objects(), before);
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_doc_stale_base_merges_like_verso_merge() {
        let root = tmp_dir();
        let content = "# Plan\n\nalpha\n\nbeta\n\ngamma\n";
        let base = init_doc_with_revision(&root, content, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let comment = serde_json::json!({
            "id": "c-beta",
            "type": "comment",
            "thread_id": "c-beta",
            "parent_comment_id": null,
            "contributor": "user-abc",
            "body": "check this",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": edit_anchor(content, &base, "beta", "beta"),
            "anchor_state": "attached",
            "status": "active",
        });
        store
            .append_comment(&serde_json::to_string(&comment).unwrap())
            .unwrap();
        let state = edits_state(store.clone());
        let mut rx = state.default_doc().unwrap().tx.subscribe();

        let (status, a) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({"content": "# Plan\n\nalpha\n\nbeta\n\ngamma ray\n", "base_rev": base}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{a}");
        let rev_a = a["rev_id"].as_str().unwrap().to_string();
        rx.try_recv().unwrap();

        let (status, b) = post_doc_as(
            &state,
            "Bob",
            serde_json::json!({"content": "# Plan\n\nalpha and omega\n\nbeta\n\ngamma\n", "base_rev": base}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{b}");
        let merged = "# Plan\n\nalpha and omega\n\nbeta\n\ngamma ray\n";
        assert_eq!(b["content"], merged);
        assert_eq!(b["merge"]["merged"], true);
        assert_eq!(b["merge"]["lww"], 0);
        let rev_m = b["rev_id"].as_str().unwrap().to_string();
        let rev_r = b["merge"]["client_rev"].as_str().unwrap().to_string();

        let event: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(event["head"], rev_m);
        assert_eq!(event["content"], merged);

        assert_eq!(store.read_head().unwrap().unwrap(), rev_m);
        assert_eq!(store.read_working_copy().unwrap(), merged);
        let r = store.read_revision(&rev_r).unwrap();
        assert_eq!(r.parents, vec![base.clone()]);
        assert_eq!(
            r.contributor,
            objects::compute_contributor_id("bob@example.com")
        );
        let m = store.read_revision(&rev_m).unwrap();
        let mut parents = vec![rev_a.clone(), rev_r.clone()];
        parents.sort();
        assert_eq!(m.parents, parents);
        assert_eq!(m.contributor, "verso-merge");
        assert_eq!(m.message.as_deref(), Some("auto-merge"));
        let contributors = store.read_contributors().unwrap();
        assert!(contributors.iter().any(|c| c.email == "bob@example.com"));
        assert!(!contributors.iter().any(|c| c.id == "verso-merge"));

        let comments = store.read_comments().unwrap();
        let c = comments.iter().find(|c| c["id"] == "c-beta").unwrap();
        assert_eq!(c["anchor_state"], "attached");
        // Both sides of the merge are as long, so the smaller ID decides which of them the
        // comment goes through. Only R moves its text.
        let moved_in = if rev_r < rev_a { &rev_r } else { &rev_m };
        assert_eq!(c["anchor"]["rev"], moved_in.as_str());
        assert_eq!(c["anchor"]["start"], merged.find("beta").unwrap());

        // `verso merge` of R into Alice's revision produces the same M.
        let alice_content = String::from_utf8(
            store
                .read_object(&store.read_revision(&rev_a).unwrap().content_hash)
                .unwrap(),
        )
        .unwrap();
        store.write_head(&rev_a).unwrap();
        store.overwrite_working_copy(&alice_content).unwrap();
        crate::cli::cmd_merge(
            root.join("document.md"),
            crate::cli::MergeSource::Revision(rev_r),
            crate::cli::MergeOptions::default(),
            true,
        )
        .unwrap();
        assert_eq!(store.read_head().unwrap().unwrap(), rev_m);

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_doc_stale_base_overlap_reports_lww() {
        let root = tmp_dir();
        let base = init_doc_with_revision(&root, "one\n\ntwo\n\nthree\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        let (_, a) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({"content": "one\n\nfirst draft\n\nthree\n", "base_rev": base}),
        )
        .await;
        let rev_a = a["rev_id"].as_str().unwrap().to_string();
        // Keep the two saves' millisecond timestamps distinct, so LWW is
        // decided by time rather than the revision-ID tie-break.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;

        let (status, b) = post_doc_as(
            &state,
            "Bob",
            serde_json::json!({"content": "one\n\nsecond pass\n\nthree\n", "base_rev": base}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{b}");
        assert_eq!(b["merge"]["lww"], 1);
        assert_eq!(b["merge"]["lww_loser"], rev_a.as_str());
        assert_eq!(b["content"], "one\n\nsecond pass\n\nthree\n");
        let loser = store.read_revision(&rev_a).unwrap();
        assert_eq!(
            String::from_utf8(store.read_object(&loser.content_hash).unwrap()).unwrap(),
            "one\n\nfirst draft\n\nthree\n"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_doc_retry_finishes_interrupted_merge() {
        let root = tmp_dir();
        let base = init_doc_with_revision(&root, "one\n\ntwo\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        let (_, a) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({"content": "ONE\n\ntwo\n", "base_rev": base}),
        )
        .await;
        let rev_a = a["rev_id"].as_str().unwrap().to_string();
        let body = serde_json::json!({"content": "one\n\nTWO\n", "base_rev": base});
        let (_, first) = post_doc_as(&state, "Bob", body.clone()).await;
        let rev_m = first["rev_id"].as_str().unwrap().to_string();

        // Simulate a save that wrote R but failed before moving HEAD to M.
        let alice_content = String::from_utf8(
            store
                .read_object(&store.read_revision(&rev_a).unwrap().content_hash)
                .unwrap(),
        )
        .unwrap();
        store.write_head(&rev_a).unwrap();
        store.overwrite_working_copy(&alice_content).unwrap();

        // R exists but isn't reachable from HEAD, so the retry completes the
        // same M rather than reporting "no changes".
        let (status, again) = post_doc_as(&state, "Bob", body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["content"], "ONE\n\nTWO\n");
        assert_eq!(again["rev_id"], rev_m.as_str());
        assert_eq!(store.read_head().unwrap().unwrap(), rev_m);

        // Now R is in HEAD's history: a further retry writes nothing and
        // reports HEAD with R as the revision holding the save.
        let (status, resp) = post_doc_as(&state, "Bob", body).await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["rev_id"], rev_m.as_str());
        assert!(resp["client_rev"].is_string(), "{resp}");
        assert_eq!(store.read_head().unwrap().unwrap(), rev_m);

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_post_doc_unknown_base_rev_returns_400() {
        let root = tmp_dir();
        init_doc_with_revision(&root, "one\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        for base in ["f".repeat(64), "../../etc/passwd".to_string()] {
            let (status, resp) = post_doc_as(
                &state,
                "Alice",
                serde_json::json!({"content": "two\n", "base_rev": base}),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(resp["error"], "unknown base_rev");
        }
        // A rejected save leaves no trace in contributors.jsonl.
        assert!(!store
            .read_contributors()
            .unwrap()
            .iter()
            .any(|c| c.email == "alice@example.com"));

        fs::remove_dir_all(&root).unwrap();
    }

    /// The editor loaded the document, then the file was appended to from a
    /// shell. A save of an edit elsewhere keeps the appended line.
    #[tokio::test]
    async fn test_post_doc_merges_disk_edit_since_load() {
        let root = tmp_dir();
        let loaded = "# Plan\n\nalpha\n\nbeta\n";
        let base = init_doc_with_revision(&root, loaded, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        fs::write(
            store.working_copy_path(),
            format!("{loaded}\nappended on disk\n"),
        )
        .unwrap();

        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({
                "content": "# Plan\n\nALPHA\n\nbeta\n",
                "base_rev": base,
                "base_content": loaded,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["disk_merged"], true);
        let expected = "# Plan\n\nALPHA\n\nbeta\n\nappended on disk\n";
        assert_eq!(resp["content"], expected);
        assert_eq!(store.read_working_copy().unwrap(), expected);
        let head = store.read_head().unwrap().unwrap();
        assert_eq!(head, resp["rev_id"].as_str().unwrap());
        let rev = store.read_revision(&head).unwrap();
        assert_eq!(rev.message.as_deref(), Some(DISK_MERGE_MESSAGE));
        assert_eq!(
            store.read_object(&rev.content_hash).unwrap(),
            expected.as_bytes()
        );
        // HEAD sits on R, the text exactly as sent, which the client is told
        // to use as its next base.
        let client_rev = resp["client_rev"].as_str().unwrap();
        assert_eq!(rev.parents, vec![client_rev.to_string()]);
        let r = store.read_revision(client_rev).unwrap();
        assert_eq!(r.parents, vec![base]);
        assert_eq!(
            store.read_object(&r.content_hash).unwrap(),
            b"# Plan\n\nALPHA\n\nbeta\n"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    /// HEAD's text and the working copy, which the next commit would record.
    fn head_and_disk(store: &Store) -> (String, String) {
        let head = store.read_head().unwrap().unwrap();
        let rev = store.read_revision(&head).unwrap();
        (
            head_content(store, &rev).unwrap(),
            store.read_working_copy().unwrap(),
        )
    }

    /// The file is edited after the save read it, once its revision is
    /// stored: the save starts over and keeps both.
    #[tokio::test]
    async fn test_post_doc_keeps_disk_edit_made_during_save() {
        let root = tmp_dir();
        let loaded = "# Plan\n\nalpha\n\nbeta\n";
        let base = init_doc_with_revision(&root, loaded, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        let _edit =
            crate::ops::outside_edit::before_next_write(&format!("{loaded}\nfrom outside\n"));
        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({
                "content": "# Plan\n\nALPHA\n\nbeta\n",
                "base_rev": base,
                "base_content": loaded,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["disk_merged"], true);
        let both = "# Plan\n\nALPHA\n\nbeta\n\nfrom outside\n".to_string();
        assert_eq!(resp["content"], both.as_str());
        assert_eq!(head_and_disk(&store), (both.clone(), both));

        fs::remove_dir_all(&root).unwrap();
    }

    /// The same, where the two can't be merged: they overlap, HEAD had moved
    /// since the client loaded, the client sent no `base_content`, or the
    /// file never stops changing. Each reports a conflict and leaves the file
    /// and HEAD alone.
    #[tokio::test]
    async fn test_post_doc_reports_conflict_for_disk_edit_made_during_save() {
        let loaded = "one\n\ntwo\n";
        let mine = "one\n\nTWO\n";
        for reason in ["overlap", "uncommitted", "no base", "changing"] {
            let root = tmp_dir();
            let base = init_doc_with_revision(&root, loaded, "testuser");
            let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
            let state = edits_state(store.clone());
            let mut body =
                serde_json::json!({"content": mine, "base_rev": base, "base_content": loaded});
            let mut outside = "one\n\ntwo\n\nfrom outside\n".to_string();
            match reason {
                "overlap" => outside = "one\n\ntwo from outside\n".to_string(),
                "uncommitted" => {
                    let bob = serde_json::json!({"content": "ONE\n\ntwo\n", "base_rev": base});
                    assert_eq!(post_doc_as(&state, "Bob", bob).await.0, StatusCode::OK);
                }
                "no base" => {
                    body.as_object_mut().unwrap().remove("base_content");
                }
                _ => {}
            }
            let head = store.read_head().unwrap();

            let _edit = if reason == "changing" {
                let mut n = 0;
                crate::ops::outside_edit::before_each_write(move |store| {
                    n += 1;
                    let text = format!("{loaded}\nfrom outside {n}\n");
                    fs::write(store.working_copy_path(), text).unwrap();
                })
            } else {
                crate::ops::outside_edit::before_next_write(&outside)
            };
            let (status, resp) = post_doc_as(&state, "Alice", body).await;
            assert_eq!(status, StatusCode::CONFLICT, "{reason}: {resp}");
            assert_eq!(resp["code"], "WORKING_COPY_CONFLICT", "{reason}");
            let expected = if reason == "no base" {
                "changing"
            } else {
                reason
            };
            assert_eq!(resp["reason"], expected);
            let on_disk = store.read_working_copy().unwrap();
            assert!(on_disk.contains("from outside"), "{reason}: {on_disk}");
            assert_eq!(resp["content"], on_disk.as_str(), "{reason}");
            assert_eq!(store.read_head().unwrap(), head, "{reason}");

            fs::remove_dir_all(&root).unwrap();
        }
    }

    /// The file is edited while a checkbox tick is saved: the tick
    /// lands on the newer text.
    #[tokio::test]
    async fn test_doc_edits_keep_disk_edit_made_during_tick() {
        let root = tmp_dir();
        let loaded = "# List\n\n- [ ] milk\n- [ ] eggs\n";
        let base = init_doc_with_revision(&root, loaded, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());
        let tick = serde_json::json!({
            "base_rev": base,
            "edits": [{
                "anchor": edit_anchor(loaded, &base, "[ ] eggs", "[ ]"),
                "replacement": "[x]",
            }],
        });

        let _edit = crate::ops::outside_edit::before_next_write(
            "# List\n\nintro from outside\n\n- [ ] milk\n- [ ] eggs\n",
        );
        let (status, resp) = post_edits(&state, tick).await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        let both = "# List\n\nintro from outside\n\n- [ ] milk\n- [x] eggs\n".to_string();
        assert_eq!(head_and_disk(&store), (both.clone(), both));

        fs::remove_dir_all(&root).unwrap();
    }

    /// A tick whose line is deleted meanwhile, or whose file never stops
    /// changing, is refused; the file and HEAD are left alone.
    #[tokio::test]
    async fn test_doc_edits_report_conflict_for_disk_edit_made_during_tick() {
        for keeps_changing in [false, true] {
            let root = tmp_dir();
            let loaded = "# List\n\n- [ ] milk\n- [ ] eggs\n";
            let base = init_doc_with_revision(&root, loaded, "testuser");
            let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
            let state = edits_state(store.clone());
            let tick = serde_json::json!({
                "base_rev": base,
                "edits": [{
                    "anchor": edit_anchor(loaded, &base, "[ ] eggs", "[ ]"),
                    "replacement": "[x]",
                }],
            });

            let mut n = 0;
            let _edit = crate::ops::outside_edit::before_each_write(move |store| {
                n += 1;
                let text = if keeps_changing {
                    format!("{loaded}\noutside {n}\n")
                } else {
                    "# List\n\n- [ ] milk\n".to_string()
                };
                fs::write(store.working_copy_path(), text).unwrap();
            });
            let (status, resp) = post_edits(&state, tick).await;
            assert_eq!(status, StatusCode::CONFLICT, "{resp}");
            // `rejected` tells the UI the text is gone; without it, to retry.
            assert_eq!(resp["rejected"].is_array(), !keeps_changing, "{resp}");
            assert_eq!(store.read_head().unwrap().unwrap(), base);
            let on_disk = store.read_working_copy().unwrap();
            assert!(!on_disk.contains("[x]"), "{on_disk}");
            assert_ne!(on_disk, loaded);

            fs::remove_dir_all(&root).unwrap();
        }
    }

    /// While one of many identical lines is ticked, another is deleted or text
    /// is inserted above them: which one was meant is unknown, so the tick is
    /// refused rather than landing on the line now nearest the old offset.
    #[tokio::test]
    async fn test_doc_edits_refuse_ambiguous_line_after_disk_edit() {
        let line = "- [ ] run tests\n";
        for outside in [
            line.repeat(19),
            format!("{}\n\n{}", "x".repeat(19), line.repeat(20)),
            format!("{}\n\n{}", "x".repeat(52), line.repeat(20)),
        ] {
            let root = tmp_dir();
            let loaded = line.repeat(20);
            let base = init_doc_with_revision(&root, &loaded, "testuser");
            let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
            let state = edits_state(store.clone());
            let at = 9 * line.len() + 2;
            let tick = serde_json::json!({
                "base_rev": base,
                "edits": [{
                    "anchor": {
                        "rev": base, "start": at, "end": at + 3, "exact": "[ ]",
                        "prefix": loaded[at - 64..at], "suffix": loaded[at + 3..at + 67],
                    },
                    "replacement": "[x]",
                }],
            });

            let _edit = crate::ops::outside_edit::before_next_write(&outside);
            let (status, resp) = post_edits(&state, tick).await;
            assert_eq!(status, StatusCode::CONFLICT, "{resp}");
            assert_eq!(resp["rejected"][0]["reason"], "not_found", "{resp}");
            assert_eq!(head_and_disk(&store), (loaded, outside));

            fs::remove_dir_all(&root).unwrap();
        }
    }

    /// Accepting a suggestion while the file is edited keeps both.
    #[tokio::test]
    async fn test_accept_suggestion_keeps_disk_edit_made_meanwhile() {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let head = init_doc_with_revision(&root, "Hello World\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let suggestion = serde_json::json!({
            "id": "aabbccdd11223344",
            "type": "suggestion",
            "contributor": "testuser",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": {"rev": head, "start": 0, "end": 5, "exact": "Hello", "prefix": "", "suffix": " World"},
            "replacement": "Hi",
            "status": "pending",
        });
        store.append_comment(&suggestion.to_string()).unwrap();

        let _edit = crate::ops::outside_edit::before_next_write("Hello World\n\nfrom outside\n");
        let resp = build_router(edits_state(store.clone()))
            .oneshot(
                Request::post("/api/suggestions/aabbccdd11223344/accept")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let both = "Hi World\n\nfrom outside\n".to_string();
        assert_eq!(head_and_disk(&store), (both.clone(), both));

        fs::remove_dir_all(&root).unwrap();
    }

    /// A disk edit to the same line the editor changed: the save is refused
    /// and nothing is written, so neither side is lost.
    #[tokio::test]
    async fn test_post_doc_conflicting_disk_edit_returns_409() {
        let root = tmp_dir();
        let loaded = "# Plan\n\nalpha\n\nbeta\n";
        let base = init_doc_with_revision(&root, loaded, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        let on_disk = "# Plan\n\nalpha from disk\n\nbeta\n";
        fs::write(store.working_copy_path(), on_disk).unwrap();

        let save = serde_json::json!({
            "content": "# Plan\n\nalpha from editor\n\nbeta\n",
            "base_rev": base,
            "base_content": loaded,
        });
        let (status, resp) = post_doc_as(&state, "Alice", save.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{resp}");
        assert_eq!(resp["code"], "WORKING_COPY_CONFLICT");
        assert_eq!(resp["reason"], "overlap");
        assert_eq!(resp["content"], on_disk);
        assert_eq!(resp["head"], base.as_str());
        assert_eq!(store.read_head().unwrap().unwrap(), base);
        assert_eq!(store.read_working_copy().unwrap(), on_disk);
        assert!(!store
            .read_contributors()
            .unwrap()
            .iter()
            .any(|c| c.email == "alice@example.com"));

        // "Overwrite": the client resends with the disk content it was shown
        // as its base, and its text wins.
        let mut overwrite = save;
        overwrite["overwrite_disk"] = serde_json::json!(on_disk);
        let (status, resp) = post_doc_as(&state, "Alice", overwrite).await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["disk_merged"], false);
        assert_eq!(
            store.read_working_copy().unwrap(),
            "# Plan\n\nalpha from editor\n\nbeta\n"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    /// HEAD moved since the client loaded and the working copy also holds
    /// uncommitted text: refused rather than overwritten.
    #[tokio::test]
    async fn test_post_doc_stale_base_with_uncommitted_disk_edit_returns_409() {
        let root = tmp_dir();
        let loaded = "one\n\ntwo\n";
        let base = init_doc_with_revision(&root, loaded, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        let (status, bob) = post_doc_as(
            &state,
            "Bob",
            serde_json::json!({"content": "ONE\n\ntwo\n", "base_rev": base}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{bob}");
        let bob_head = bob["rev_id"].as_str().unwrap().to_string();
        fs::write(store.working_copy_path(), "ONE\n\ntwo\n\nthree\n").unwrap();

        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({
                "content": "one\n\nTWO\n",
                "base_rev": base,
                "base_content": loaded,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{resp}");
        // The appended line doesn't overlap Alice's edit; the reason says so.
        assert_eq!(resp["reason"], "uncommitted");
        assert_eq!(store.read_head().unwrap().unwrap(), bob_head);
        assert_eq!(store.read_working_copy().unwrap(), "ONE\n\ntwo\n\nthree\n");

        // "Overwrite": resent with the disk text as its base, the save is
        // merged with Bob's commit (as any stale-base save is) and the result
        // replaces the uncommitted line, as the user chose.
        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({
                "content": "one\n\nTWO\n",
                "base_rev": base,
                "base_content": loaded,
                "overwrite_disk": "ONE\n\ntwo\n\nthree\n",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["merge"]["merged"], true);
        assert_eq!(resp["merge"]["lww"], 0);
        assert_eq!(resp["disk_merged"], false);
        assert_eq!(resp["content"], "ONE\n\nTWO\n");
        assert_eq!(store.read_working_copy().unwrap(), "ONE\n\nTWO\n");

        fs::remove_dir_all(&root).unwrap();
    }

    /// HEAD moved by a save (which leaves the working copy at HEAD): the
    /// stale-base revision merge still runs when `base_content` is sent.
    #[tokio::test]
    async fn test_post_doc_stale_base_with_base_content_still_merges() {
        let root = tmp_dir();
        let loaded = "one\n\ntwo\n";
        let base = init_doc_with_revision(&root, loaded, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        let (status, bob) = post_doc_as(
            &state,
            "Bob",
            serde_json::json!({"content": "ONE\n\ntwo\n", "base_rev": base}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{bob}");

        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({
                "content": "one\n\nTWO\n",
                "base_rev": base,
                "base_content": loaded,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["merge"]["merged"], true);
        assert_eq!(resp["content"], "ONE\n\nTWO\n");

        fs::remove_dir_all(&root).unwrap();
    }

    /// "Overwrite" with text equal to HEAD (the editor's edit happened to
    /// match HEAD): no revision, but the disk edit is replaced as asked.
    #[tokio::test]
    async fn test_post_doc_overwrite_with_head_text_rewrites_working_copy() {
        let root = tmp_dir();
        let loaded = "one\n\ntwo\n";
        let base = init_doc_with_revision(&root, loaded, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        let on_disk = "one\n\ntwo from disk\n";
        fs::write(store.working_copy_path(), on_disk).unwrap();
        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({
                "content": loaded,
                "base_rev": base,
                "base_content": "one\n\nedited\n",
                "overwrite_disk": on_disk,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
        assert_eq!(resp["error"], "no changes");
        assert_eq!(store.read_head().unwrap().unwrap(), base);
        assert_eq!(store.read_working_copy().unwrap(), loaded);

        fs::remove_dir_all(&root).unwrap();
    }

    /// A base that differs from the working copy only in what
    /// canonicalization normalizes (CRLF, trailing whitespace) is unchanged.
    #[tokio::test]
    async fn test_post_doc_base_content_compared_canonically() {
        let root = tmp_dir();
        let base = init_doc_with_revision(&root, "one\n\ntwo\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({
                "content": "one\n\nTWO\n",
                "base_rev": base,
                "base_content": "one \r\n\r\ntwo\r\n",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["disk_merged"], false);
        assert_eq!(store.read_working_copy().unwrap(), "one\n\nTWO\n");

        fs::remove_dir_all(&root).unwrap();
    }

    /// Without `base_content` (older clients) the save isn't checked
    /// against the file and overwrites it, as before.
    #[tokio::test]
    async fn test_post_doc_without_base_content_overwrites_working_copy() {
        let root = tmp_dir();
        let base = init_doc_with_revision(&root, "one\n\ntwo\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        fs::write(store.working_copy_path(), "one\n\ntwo from disk\n").unwrap();
        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({"content": "one\n\nTWO\n", "base_rev": base}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(store.read_working_copy().unwrap(), "one\n\nTWO\n");

        fs::remove_dir_all(&root).unwrap();
    }

    /// A save merged a disk edit; the user kept typing on the text they had
    /// sent, and someone else committed before the next save. That save's
    /// `base_rev` is the disk merge but its `base_content` is the text sent:
    /// the disk edit must survive the revision merge.
    #[tokio::test]
    async fn test_post_doc_after_disk_merge_keeps_disk_text_when_head_moves() {
        let root = tmp_dir();
        let loaded = "one\n\ntwo\n\nthree\n";
        let base = init_doc_with_revision(&root, loaded, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        fs::write(store.working_copy_path(), format!("{loaded}\nfrom disk\n")).unwrap();
        let sent = "ONE\n\ntwo\n\nthree\n";
        let (status, first) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({"content": sent, "base_rev": base, "base_content": loaded}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["disk_merged"], true);
        let merged_rev = first["rev_id"].as_str().unwrap().to_string();

        let (status, bob) = post_doc_as(
            &state,
            "Bob",
            serde_json::json!({
                "content": "ONE\n\ntwo\n\nTHREE\n\nfrom disk\n",
                "base_rev": merged_rev,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{bob}");

        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({
                "content": "ONE\n\nTWO\n\nthree\n",
                "base_rev": merged_rev,
                "base_content": sent,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        let expected = "ONE\n\nTWO\n\nTHREE\n\nfrom disk\n";
        assert_eq!(resp["content"], expected);
        assert_eq!(store.read_working_copy().unwrap(), expected);

        fs::remove_dir_all(&root).unwrap();
    }

    /// Overwrite after the HEAD-moved conflict, with the editor's text equal
    /// to its base revision's: nothing to commit, but the uncommitted disk
    /// text is replaced by HEAD, as the user chose.
    #[tokio::test]
    async fn test_post_doc_stale_no_changes_overwrite_resets_working_copy_to_head() {
        let root = tmp_dir();
        let loaded = "one\n\ntwo\n";
        let base = init_doc_with_revision(&root, loaded, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        let (status, bob) = post_doc_as(
            &state,
            "Bob",
            serde_json::json!({"content": "ONE\n\ntwo\n", "base_rev": base}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{bob}");
        let on_disk = "ONE\n\ntwo\n\nuncommitted\n";
        fs::write(store.working_copy_path(), on_disk).unwrap();

        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({
                "content": loaded,
                "base_rev": base,
                "base_content": loaded,
                "overwrite_disk": on_disk,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
        assert_eq!(resp["error"], "no changes");
        assert_eq!(store.read_working_copy().unwrap(), "ONE\n\ntwo\n");

        fs::remove_dir_all(&root).unwrap();
    }

    /// HEAD moved, then the file was reverted on disk to exactly the text
    /// the client loaded. Saving would undo that reversion: ask first.
    #[tokio::test]
    async fn test_post_doc_stale_base_with_disk_reverted_to_base_returns_409() {
        let root = tmp_dir();
        let loaded = "one\n\ntwo\n";
        let base = init_doc_with_revision(&root, loaded, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        let (status, bob) = post_doc_as(
            &state,
            "Bob",
            serde_json::json!({"content": "ONE\n\ntwo\n", "base_rev": base}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{bob}");
        fs::write(store.working_copy_path(), loaded).unwrap();

        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({"content": "one\n\nTWO\n", "base_rev": base, "base_content": loaded}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{resp}");
        assert_eq!(resp["reason"], "uncommitted");
        assert_eq!(store.read_working_copy().unwrap(), loaded);

        fs::remove_dir_all(&root).unwrap();
    }

    /// After a disk-merged save the user edited a line the disk merge had
    /// changed, and someone committed: the rebase conflicts. Overwrite must
    /// then go through, still keeping the other commit.
    #[tokio::test]
    async fn test_post_doc_overwrite_skips_rebase_conflict() {
        let root = tmp_dir();
        let loaded = "one\n\ntwo\n\nthree\n";
        let base = init_doc_with_revision(&root, loaded, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        fs::write(store.working_copy_path(), "one\n\ntwo\n\nthree from disk\n").unwrap();
        let sent = "ONE\n\ntwo\n\nthree\n";
        let (status, first) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({"content": sent, "base_rev": base, "base_content": loaded}),
        )
        .await;
        assert_eq!(first["disk_merged"], true, "{first}");
        let merged_rev = first["rev_id"].as_str().unwrap().to_string();
        let (status_bob, bob) = post_doc_as(
            &state,
            "Bob",
            serde_json::json!({
                "content": "ONE\n\nTWO\n\nthree from disk\n",
                "base_rev": merged_rev,
            }),
        )
        .await;
        assert_eq!(
            (status, status_bob),
            (StatusCode::OK, StatusCode::OK),
            "{bob}"
        );

        let save = serde_json::json!({
            "content": "ONE\n\ntwo\n\nthree from editor\n",
            "base_rev": merged_rev,
            "base_content": sent,
        });
        let (status, resp) = post_doc_as(&state, "Alice", save.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{resp}");
        assert_eq!(resp["reason"], "overlap");

        let mut overwrite = save;
        overwrite["overwrite_disk"] = resp["content"].clone();
        let (status, resp) = post_doc_as(&state, "Alice", overwrite).await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["content"], "ONE\n\nTWO\n\nthree from editor\n");

        fs::remove_dir_all(&root).unwrap();
    }

    /// A draft left by typing during a disk-merged save, restored with HEAD
    /// still at that merge: its `base_content` is the text it sent, so the
    /// disk text the merge added is kept.
    #[tokio::test]
    async fn test_post_doc_post_merge_draft_at_same_head_keeps_disk_text() {
        let root = tmp_dir();
        let loaded = "one\n\ntwo\n";
        let base = init_doc_with_revision(&root, loaded, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        fs::write(store.working_copy_path(), format!("{loaded}\nfrom disk\n")).unwrap();
        let sent = "ONE\n\ntwo\n";
        let (status, first) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({"content": sent, "base_rev": base, "base_content": loaded}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let merged_rev = first["rev_id"].as_str().unwrap();

        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({
                "content": "ONE\n\nTWO\n",
                "base_rev": merged_rev,
                "base_content": sent,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["content"], "ONE\n\nTWO\n\nfrom disk\n");

        fs::remove_dir_all(&root).unwrap();
    }

    /// A save of a document past axum's 2 MiB default body limit, carrying
    /// it three times over, is accepted.
    #[tokio::test]
    async fn test_post_doc_accepts_large_document_with_base_and_overwrite() {
        let root = tmp_dir();
        let paragraph = "lorem ipsum dolor sit amet ".repeat(40);
        let loaded: String = (0..1200).map(|i| format!("{i} {paragraph}\n\n")).collect();
        assert!(loaded.len() > 1_200_000);
        let base = init_doc_with_revision(&root, &loaded, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        let content = format!("# Edited\n\n{loaded}");
        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({
                "content": content,
                "base_rev": base,
                "base_content": loaded,
                "overwrite_disk": loaded,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");

        fs::remove_dir_all(&root).unwrap();
    }

    /// With auto-resolve on, the editor appends C and the disk appends D;
    /// the first response is lost and the identical request is retried. The
    /// retry must not keep-both C a second time.
    #[tokio::test]
    async fn test_post_doc_retry_of_disk_merged_save_is_idempotent() {
        let root = tmp_dir();
        let loaded = "A\n";
        let base = init_doc_with_revision(&root, loaded, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let mut config = store.read_config().unwrap();
        config.merge.auto_resolve = true;
        store.write_config(&config).unwrap();
        let state = edits_state(store.clone());

        fs::write(store.working_copy_path(), "A\n\nD\n").unwrap();
        let body =
            serde_json::json!({"content": "A\n\nC\n", "base_rev": base, "base_content": loaded});
        let (status, first) = post_doc_as(&state, "Alice", body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["disk_merged"], true);
        let merged = first["content"].as_str().unwrap().to_string();
        assert_eq!(merged.matches('C').count(), 1, "{merged}");
        assert_eq!(merged.matches('D').count(), 1, "{merged}");

        let (status, again) = post_doc_as(&state, "Alice", body).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["rev_id"], first["rev_id"]);
        assert_eq!(again["client_rev"], first["client_rev"]);
        assert_eq!(store.read_working_copy().unwrap(), merged);

        fs::remove_dir_all(&root).unwrap();
    }

    /// The editor opened on uncommitted text, and HEAD has moved since, so the
    /// save is rebased onto its base revision and stored as other text than was
    /// sent. Sent again, it is still recognized, and the revision is named.
    #[tokio::test]
    async fn test_post_doc_retry_of_rebased_save_names_its_revision() {
        let root = tmp_dir();
        let base = init_doc_with_revision(&root, "A\n\nB\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());
        // Bob's save replaces the uncommitted "Disk" that Alice's editor has.
        let bob = serde_json::json!({"content": "A\n\nB2\n", "base_rev": base});
        let (status, bob) = post_doc_as(&state, "Bob", bob).await;
        assert_eq!(status, StatusCode::OK, "{bob}");

        let body = serde_json::json!({
            "content": "A2\n\nB\n\nDisk\n",
            "base_rev": base,
            "base_content": "A\n\nB\n\nDisk\n",
        });
        let (status, first) = post_doc_as(&state, "Alice", body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let client = first["client_rev"].as_str().unwrap();
        let hash = store.read_revision(client).unwrap().content_hash;
        assert_eq!(store.read_object(&hash).unwrap(), b"A2\n\nB\n");
        // Another commit, so the text isn't HEAD's either.
        let carol = serde_json::json!({"content": "A2\n\nB2\n\nC\n", "base_rev": first["rev_id"]});
        let (status, carol) = post_doc_as(&state, "Carol", carol).await;
        assert_eq!(status, StatusCode::OK, "{carol}");

        let (status, again) = post_doc_as(&state, "Alice", body).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["client_rev"], first["client_rev"]);
        assert_eq!(again["rev_id"], carol["rev_id"]);

        fs::remove_dir_all(&root).unwrap();
    }

    /// The reply to a save that added a paragraph is lost, and the paragraph is
    /// changed since. The page sends the first save again, then the new text on
    /// the revision named in the answer: only the new paragraph is left, with
    /// what others committed meanwhile. The same if the first never arrived.
    #[tokio::test]
    async fn test_post_doc_changed_text_after_lost_reply() {
        for arrived in [true, false] {
            let root = tmp_dir();
            let loaded = "Intro.\n\nPlan.\n";
            let base = init_doc_with_revision(&root, loaded, "testuser");
            let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
            let mut config = store.read_config().unwrap();
            config.merge.auto_resolve = true;
            store.write_config(&config).unwrap();
            let state = edits_state(store.clone());

            let first = serde_json::json!({
                "content": "Intro.\n\nPlan.\n\nWe ship today.\n",
                "base_rev": base,
                "base_content": loaded,
            });
            let mut saved = None;
            if arrived {
                let (status, lost) = post_doc_as(&state, "Alice", first.clone()).await;
                assert_eq!(status, StatusCode::OK, "{lost}");
                saved = Some(lost["rev_id"].clone());
            }
            let head = store.read_head().unwrap().unwrap();
            let now = store.read_working_copy().unwrap();
            let theirs = serde_json::json!({
                "content": now.replace("Intro.", "Introduction."),
                "base_rev": head,
                "base_content": now,
            });
            let (status, other) = post_doc_as(&state, "Bob", theirs).await;
            assert_eq!(status, StatusCode::OK, "{other}");

            let (status, again) = post_doc_as(&state, "Alice", first.clone()).await;
            assert_eq!(status, StatusCode::OK, "{again}");
            if let Some(saved) = saved {
                assert_eq!(again["client_rev"], saved);
            }
            let (status, next) = post_doc_as(
                &state,
                "Alice",
                serde_json::json!({
                    "content": "Intro.\n\nPlan.\n\nWe ship on Friday.\n",
                    "base_rev": again["client_rev"],
                    "base_content": first["content"],
                }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{next}");
            assert_eq!(
                store.read_working_copy().unwrap(),
                "Introduction.\n\nPlan.\n\nWe ship on Friday.\n",
                "arrived: {arrived}"
            );

            fs::remove_dir_all(&root).unwrap();
        }
    }

    /// Save alpha -> beta from r0, lose the response, retry. The retry names
    /// the revision holding beta, so the client's base revision and base text
    /// agree, and its next save (beta -> gamma) commits without a conflict.
    #[tokio::test]
    async fn test_post_doc_retry_reports_saved_revision_as_next_base() {
        let root = tmp_dir();
        let r0 = init_doc_with_revision(&root, "alpha\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        let body =
            serde_json::json!({"content": "beta\n", "base_rev": r0, "base_content": "alpha\n"});
        let (status, first) = post_doc_as(&state, "Alice", body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let r1 = first["rev_id"].as_str().unwrap().to_string();

        let (status, again) = post_doc_as(&state, "Alice", body).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["rev_id"], r1.as_str());
        assert_eq!(again["client_rev"], r1.as_str());

        let (status, next) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({"content": "gamma\n", "base_rev": r1, "base_content": "beta\n"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{next}");
        assert_eq!(store.read_working_copy().unwrap(), "gamma\n");

        fs::remove_dir_all(&root).unwrap();
    }

    /// The file was deleted while the editor was open: Save recreates it,
    /// as it does without `base_content`.
    #[tokio::test]
    async fn test_post_doc_recreates_deleted_working_copy() {
        let root = tmp_dir();
        let loaded = "one\n\ntwo\n";
        let base = init_doc_with_revision(&root, loaded, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        fs::remove_file(store.working_copy_path()).unwrap();
        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({"content": "one\n\nTWO\n", "base_rev": base, "base_content": loaded}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["disk_merged"], false);
        assert_eq!(store.read_working_copy().unwrap(), "one\n\nTWO\n");

        // Deleted again, and saved with HEAD's text: nothing to commit, but
        // the file comes back.
        let head = resp["rev_id"].as_str().unwrap().to_string();
        fs::remove_file(store.working_copy_path()).unwrap();
        let (status, resp) = post_doc_as(
            &state,
            "Alice",
            serde_json::json!({"content": "one\n\nTWO\n", "base_rev": head, "base_content": "one\n\nTWO\n"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
        assert_eq!(store.read_working_copy().unwrap(), "one\n\nTWO\n");

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_save_error_message_leaves_out_server_paths() {
        let root = tmp_dir();
        init_doc_with_revision(&root, "one\n", "testuser");
        let store = Store::open_for_file(&root.join("document.md")).unwrap();
        let wc = store.working_copy_path();
        let err = anyhow::anyhow!(
            "failed to read working copy: {}; also {}",
            wc.display(),
            store.verso_dir().join("objects/ab").display()
        );
        let resp = AppError(err).into_response_for(&store);
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json["error"],
            "failed to read working copy: document.md; also objects/ab"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_merge_disk_changes() {
        let base = "a\n\nb\n\nc\n";
        assert_eq!(
            merge_disk_changes(base, base, "a\n\nB\n\nc\n", false),
            DiskChanges::None
        );
        assert_eq!(
            merge_disk_changes(base, "A\n\nb\n\nc\n", "a\n\nb\n\nC\n", false),
            DiskChanges::Merged("A\n\nb\n\nC\n".to_string())
        );
        assert_eq!(
            merge_disk_changes(base, "a\n\nb1\n\nc\n", "a\n\nb2\n\nc\n", false),
            DiskChanges::Conflict(DiskConflictReason::Overlap)
        );
        // Both insert at the same point: a conflict unless auto-resolve is on,
        // which keeps both.
        let base = "a\n\nc\n";
        let (working, client) = ("a\n\nX\n\nc\n", "a\n\nY\n\nc\n");
        assert_eq!(
            merge_disk_changes(base, working, client, false),
            DiskChanges::Conflict(DiskConflictReason::Overlap)
        );
        let DiskChanges::Merged(merged) = merge_disk_changes(base, working, client, true) else {
            panic!("auto-resolve should merge an insertion at the same point");
        };
        assert!(merged.contains("X") && merged.contains("Y"), "{merged}");
        // Disk indented a line into a code block while the client reworded
        // it: whitespace resolution would drop the indent, so it conflicts.
        assert_eq!(
            merge_disk_changes("alpha\n", "    alpha\n", "beta\n", true),
            DiskChanges::Conflict(DiskConflictReason::Overlap)
        );
    }

    /// Edits in different places still conflict when one side is over the
    /// edit distance cap (spec §8.2.1), and aren't described as overlapping.
    #[test]
    fn test_merge_disk_changes_over_the_cap() {
        let added: String = (0..=verso_core::merge::MAX_LINE_EDIT_DISTANCE)
            .map(|i| format!("- item {i}\n"))
            .collect();
        let base = "a\n\nb\n";
        let reason = DiskConflictReason::WholeDocument;
        assert_eq!(
            merge_disk_changes(base, &format!("{base}\n{added}"), "A\n\nb\n", true),
            DiskChanges::Conflict(reason)
        );
        assert_eq!(serde_json::json!(reason), "whole_document");
    }

    #[tokio::test]
    async fn test_doc_edits_two_clients_same_base_both_apply() {
        let root = tmp_dir();
        let content = "# Packing\n\n- [ ] socks\n- [ ] shoes\n";
        let base = init_doc_with_revision(&root, content, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        // Both clients loaded `base`. Client A ticks socks.
        let (status, a) = post_edits(
            &state,
            serde_json::json!({
                "base_rev": base,
                "message": "Check socks",
                "edits": [{"anchor": edit_anchor(content, &base, "[ ] socks", " "), "replacement": "x"}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(a["rejected"], serde_json::json!([]));
        let rev_a = a["rev_id"].as_str().unwrap().to_string();
        assert_eq!(a["content"], "# Packing\n\n- [x] socks\n- [ ] shoes\n");

        // Client B, still on `base`, ticks shoes. Its anchor's prefix still
        // reads "- [ ] socks", but A's edit must not be reverted.
        let (status, b) = post_edits(
            &state,
            serde_json::json!({
                "base_rev": base,
                "edits": [{"anchor": edit_anchor(content, &base, "[ ] shoes", " "), "replacement": "x"}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{b}");
        assert_eq!(b["content"], "# Packing\n\n- [x] socks\n- [x] shoes\n");

        let head = store.read_head().unwrap().unwrap();
        assert_eq!(head, b["rev_id"].as_str().unwrap());
        let head_rev = store.read_revision(&head).unwrap();
        assert_eq!(head_rev.parents, vec![rev_a.clone()]);
        assert_eq!(head_rev.message.as_deref(), Some("edit"));
        assert_eq!(
            store.read_revision(&rev_a).unwrap().message.as_deref(),
            Some("Check socks")
        );
        let head_content =
            String::from_utf8(store.read_object(&head_rev.content_hash).unwrap()).unwrap();
        assert_eq!(head_content, "# Packing\n\n- [x] socks\n- [x] shoes\n");
        assert_eq!(store.read_working_copy().unwrap(), head_content);
        assert!(store
            .read_contributors()
            .unwrap()
            .iter()
            .any(|c| c.email == "alice@example.com"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_doc_edits_adjacent_comment_stays_attached() {
        let root = tmp_dir();
        let content = "- [ ] socks\n- [ ] shoes\n";
        let base = init_doc_with_revision(&root, content, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());

        let comment = serde_json::json!({
            "id": "c-socks",
            "type": "comment",
            "thread_id": "c-socks",
            "parent_comment_id": null,
            "contributor": "user-abc",
            "body": "wool please",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": edit_anchor(content, &base, "socks", "socks"),
            "anchor_state": "attached",
            "status": "active",
        });
        store
            .append_comment(&serde_json::to_string(&comment).unwrap())
            .unwrap();
        let state = edits_state(store.clone());

        let (status, resp) = post_edits(
            &state,
            serde_json::json!({
                "base_rev": base,
                "edits": [{"anchor": edit_anchor(content, &base, "[ ] socks", " "), "replacement": "x"}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resp["content"], "- [x] socks\n- [ ] shoes\n");

        let comments = store.read_comments().unwrap();
        let c = comments.iter().find(|c| c["id"] == "c-socks").unwrap();
        assert_eq!(c["anchor_state"], "attached");
        assert_eq!(c["anchor"]["exact"], "socks");
        assert_eq!(c["anchor"]["start"], 6);

        fs::remove_dir_all(&root).unwrap();
    }

    /// Comments whose quoted text includes the marker being toggled: the
    /// anchor's text changes, and the comment follows it.
    #[tokio::test]
    async fn test_doc_edits_comment_including_toggled_marker_survives() {
        let root = tmp_dir();
        let content = "# Packing\n\n- [ ] wool socks\n- [ ] hiking shoes\n";
        let base = init_doc_with_revision(&root, content, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let anchored = [
            ("c-line", "- [ ] hiking shoes", "- [x] hiking shoes"),
            (
                "c-span",
                "socks\n- [ ] hiking shoes",
                "socks\n- [x] hiking shoes",
            ),
        ];
        for (id, exact, _) in anchored {
            let comment = serde_json::json!({
                "id": id,
                "type": "comment",
                "thread_id": id,
                "parent_comment_id": null,
                "contributor": "user-abc",
                "body": "the old ones",
                "created_at": "2025-01-01T00:00:00.000Z",
                "last_modified": "2025-01-01T00:00:00.000Z",
                "anchor": edit_anchor(content, &base, exact, exact),
                "anchor_state": "attached",
                "status": "active",
            });
            store
                .append_comment(&serde_json::to_string(&comment).unwrap())
                .unwrap();
        }
        let state = edits_state(store.clone());

        let (status, resp) = post_edits(
            &state,
            serde_json::json!({
                "base_rev": base,
                "edits": [{"anchor": edit_anchor(content, &base, "[ ] hiking", " "), "replacement": "x"}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");

        let comments = store.read_comments().unwrap();
        for (id, _, toggled) in anchored {
            let c = comments.iter().find(|c| c["id"] == id).unwrap();
            assert_eq!(c["anchor_state"], "attached", "{id}");
            assert_eq!(c["anchor"]["exact"], toggled, "{id}");
        }

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_doc_edits_resolve_against_working_copy() {
        let root = tmp_dir();
        let committed = "- [ ] socks\n- [ ] shoes\n";
        let base = init_doc_with_revision(&root, committed, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        // Uncommitted local change: a line above the checklist.
        let working = "Remember the passport!\n\n- [ ] socks\n- [ ] shoes\n";
        store.overwrite_working_copy(working).unwrap();
        let state = edits_state(store.clone());

        // The client builds its anchor from GET /api/doc.
        let doc =
            build_doc_response(DocRegistry::single(store.clone()).default_doc().unwrap()).unwrap();
        assert_eq!(doc.content, working);
        assert_eq!(doc.head.as_deref(), Some(base.as_str()));

        let (status, resp) = post_edits(
            &state,
            serde_json::json!({
                "base_rev": base,
                "edits": [{"anchor": edit_anchor(&doc.content, &base, "[ ] shoes", " "), "replacement": "x"}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        let expected = "Remember the passport!\n\n- [ ] socks\n- [x] shoes\n";
        assert_eq!(resp["content"], expected);
        assert_eq!(store.read_working_copy().unwrap(), expected);
        let head = store
            .read_revision(&store.read_head().unwrap().unwrap())
            .unwrap();
        assert_eq!(
            String::from_utf8(store.read_object(&head.content_hash).unwrap()).unwrap(),
            expected
        );

        // An edit that doesn't change the working copy is a no-op, even
        // though the working copy differs from HEAD.
        let local = "Unsaved note\n\n- [ ] socks\n- [x] shoes\n";
        store.overwrite_working_copy(local).unwrap();
        let (status, resp) = post_edits(
            &state,
            serde_json::json!({
                "base_rev": base,
                "edits": [{"anchor": edit_anchor(local, &base, "socks", "socks"), "replacement": "socks"}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(resp["error"], "no changes");
        assert_eq!(store.read_working_copy().unwrap(), local);

        // Likewise for an edit whose only effect canonicalizes away (a single
        // trailing space is stripped).
        let (status, resp) = post_edits(
            &state,
            serde_json::json!({
                "base_rev": base,
                "edits": [{"anchor": edit_anchor(local, &base, "socks", "socks"), "replacement": "socks "}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(resp["error"], "no changes");
        assert_eq!(store.read_working_copy().unwrap(), local);

        // An edit that brings the working copy back to HEAD's text: nothing
        // to commit, but the file is written and the reader told so.
        let head_id = store.read_head().unwrap().unwrap();
        let unticked = "Remember the passport!\n\n- [ ] socks\n- [ ] shoes\n";
        store.overwrite_working_copy(unticked).unwrap();
        // A comment made on that working copy names HEAD as its revision, but
        // quotes the unticked marker HEAD doesn't have.
        let comment = serde_json::json!({
            "id": "c-wc",
            "type": "comment",
            "thread_id": "c-wc",
            "parent_comment_id": null,
            "contributor": "user-abc",
            "body": "buy new ones",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": edit_anchor(unticked, &head_id, "socks\n- [ ] shoes", "socks\n- [ ] shoes"),
            "anchor_state": "attached",
            "status": "active",
        });
        store
            .append_comment(&serde_json::to_string(&comment).unwrap())
            .unwrap();
        // A suggestion made there too: its text is gone from HEAD, so it goes
        // stale, still naming the revision it was made on.
        let mut suggestion = comment.clone();
        suggestion["id"] = "s-wc".into();
        suggestion["type"] = "suggestion".into();
        suggestion["status"] = "pending".into();
        suggestion["replacement"] = "socks".into();
        store
            .append_comment(&serde_json::to_string(&suggestion).unwrap())
            .unwrap();
        // And a comment on one word less, which is then too different.
        let mut stale = comment.clone();
        stale["id"] = "c-stale".into();
        stale["anchor"] = edit_anchor(unticked, &head_id, "[ ] shoes", "[ ] shoes");
        store
            .append_comment(&serde_json::to_string(&stale).unwrap())
            .unwrap();
        // And a comment on text HEAD never had.
        let mut orphan = comment.clone();
        orphan["id"] = "c-gone".into();
        orphan["anchor"]["exact"] = "Völlig anderer Satz über das Wetter in Lissabon.".into();
        orphan["anchor"]["prefix"] = "".into();
        orphan["anchor"]["suffix"] = "".into();
        store
            .append_comment(&serde_json::to_string(&orphan).unwrap())
            .unwrap();
        let (status, resp) = post_edits(
            &state,
            serde_json::json!({
                "base_rev": head_id,
                "edits": [{"anchor": edit_anchor(unticked, &head_id, "[ ] shoes", " "), "replacement": "x"}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["rev_id"], head_id.as_str());
        assert_eq!(resp["content"], expected);
        assert_eq!(store.read_working_copy().unwrap(), expected);
        assert_eq!(store.read_head().unwrap().unwrap(), head_id);
        let comments = store.read_comments().unwrap();
        let c = comments.iter().find(|c| c["id"] == "c-wc").unwrap();
        assert_eq!(c["anchor_state"], "attached");
        assert_eq!(c["anchor"]["exact"], "socks\n- [x] shoes");
        assert_eq!(c["anchor"]["rev"], head_id.as_str());
        let stored = comments.iter().find(|c| c["id"] == "c-stale").unwrap();
        assert_eq!(stored["anchor"], stale["anchor"]);
        for (id, state) in [
            ("s-wc", "stale"),
            ("c-stale", "stale"),
            ("c-gone", "orphaned"),
        ] {
            let c = comments.iter().find(|c| c["id"] == id).unwrap();
            assert_eq!(c["anchor_state"], state, "{id}");
            assert_eq!(c["anchor"]["rev"], head_id.as_str(), "{id}");
        }

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_doc_edits_deleted_duplicate_is_rejected() {
        let root = tmp_dir();
        let content = "- [ ] socks\n- [ ] socks\n";
        let base = init_doc_with_revision(&root, content, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store);

        // Client A deletes the second of two identical items.
        let second = content.rfind("- [ ] socks").unwrap();
        let chars: Vec<char> = content.chars().collect();
        let (status, _) = post_edits(
            &state,
            serde_json::json!({
                "base_rev": base,
                "edits": [{"anchor": {
                    "rev": base, "start": second, "end": chars.len(),
                    "exact": "- [ ] socks\n",
                    "prefix": &content[..second], "suffix": "",
                }, "replacement": ""}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Client B, still on the base, ticks that deleted item. The surviving
        // twin must not be ticked instead.
        let (status, resp) = post_edits(
            &state,
            serde_json::json!({
                "base_rev": base,
                "edits": [{"anchor": {
                    "rev": base, "start": second + 3, "end": second + 4,
                    "exact": " ",
                    "prefix": &content[..second + 3], "suffix": &content[second + 4..],
                }, "replacement": "x"}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{resp}");
        assert_eq!(resp["content"], "- [ ] socks\n");
        assert_eq!(
            resp["rejected"],
            serde_json::json!([{"index": 0, "reason": "not_found"}])
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_doc_edits_partial_and_conflict() {
        let root = tmp_dir();
        let content = "- [ ] socks\n- [ ] shoes\n";
        let base = init_doc_with_revision(&root, content, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        // An edit whose text isn't in the document.
        let mut gone = serde_json::json!({
            "anchor": edit_anchor(content, &base, "shoes", "shoes"),
            "replacement": "sandals",
        });
        gone["anchor"]["exact"] = "boots".into();

        let (status, resp) = post_edits(
            &state,
            serde_json::json!({
                "base_rev": base,
                "edits": [
                    gone.clone(),
                    {"anchor": edit_anchor(content, &base, "[ ] socks", " "), "replacement": "x"},
                ],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            resp["rejected"],
            serde_json::json!([{"index": 0, "reason": "not_found"}])
        );
        assert_eq!(resp["content"], "- [x] socks\n- [ ] shoes\n");
        let head = resp["rev_id"].as_str().unwrap().to_string();

        let (status, resp) = post_edits(
            &state,
            serde_json::json!({"base_rev": base, "edits": [gone]}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(resp["error"], "no edits could be applied");
        assert_eq!(resp["head"], head);
        assert_eq!(resp["content"], "- [x] socks\n- [ ] shoes\n");
        assert_eq!(
            resp["rejected"],
            serde_json::json!([{"index": 0, "reason": "not_found"}])
        );
        assert_eq!(store.read_head().unwrap().unwrap(), head);

        // Overlapping edits are rejected with a reason that tells the client
        // a plain retry won't help.
        let (status, resp) = post_edits(
            &state,
            serde_json::json!({
                "base_rev": base,
                "edits": [
                    {"anchor": edit_anchor(content, &base, "shoes", "shoes"), "replacement": "boots"},
                    {"anchor": edit_anchor(content, &base, "shoes", "hoe"), "replacement": "x"},
                ],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            resp["rejected"],
            serde_json::json!([
                {"index": 0, "reason": "overlap"},
                {"index": 1, "reason": "overlap"},
            ])
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_doc_edits_bad_requests_return_400() {
        let root = tmp_dir();
        let content = "- [ ] socks\n";
        let base = init_doc_with_revision(&root, content, "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let state = edits_state(store.clone());

        let (status, resp) =
            post_edits(&state, serde_json::json!({"base_rev": base, "edits": []})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(resp["error"], "no edits");

        let (status, resp) = post_edits(&state, serde_json::json!({"edits": "nope"})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(resp["error"].is_string());

        // Replacing a span with identical text leaves HEAD unchanged.
        let (status, resp) = post_edits(
            &state,
            serde_json::json!({
                "base_rev": base,
                "edits": [{"anchor": edit_anchor(content, &base, "socks", "socks"), "replacement": "socks"}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(resp["error"], "no changes");
        assert_eq!(store.read_head().unwrap().unwrap(), base);

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_non_ascii_identity_in_body() {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let base = init_doc_with_revision(&root, "one\n\ntwo\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let router = build_router(edits_state(store.clone()));
        let who = |mut body: serde_json::Value, name: &str| {
            body["author_name"] = serde_json::json!(name);
            body["author_email"] = serde_json::json!("Li@example.com");
            body
        };
        let send = |path: String, body: serde_json::Value| {
            let router = router.clone();
            async move {
                let req = Request::post(format!("/api{path}"))
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap();
                let resp = router.oneshot(req).await.unwrap();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
                assert!(status.is_success(), "{path}: {status} {json}");
                json
            }
        };
        // The ID is that of the email, whatever the name and however it's sent.
        let id = verso_core::objects::compute_contributor_id("li@example.com");
        let anchor = serde_json::json!({
            "rev": base, "start": 0, "end": 3, "exact": "one", "prefix": "", "suffix": "",
        });

        for name in ["李雷", "José"] {
            let comment = send(
                "/comments".into(),
                who(serde_json::json!({"body": name}), name),
            )
            .await;
            assert_eq!(comment["contributor_name"], name);
            assert_eq!(comment["contributor_email"], "Li@example.com");
            assert_eq!(comment["contributor"], id);

            let cid = comment["id"].as_str().unwrap();
            let resolved = send(
                format!("/comments/{cid}/resolve"),
                who(serde_json::json!({}), name),
            )
            .await;
            assert_eq!(resolved["resolved_by"], id);

            let suggestion = send(
                "/suggestions".into(),
                who(
                    serde_json::json!({"replacement": name, "anchor": anchor}),
                    name,
                ),
            )
            .await;
            assert_eq!(suggestion["contributor_name"], name);
            assert_eq!(suggestion["contributor"], id);
        }

        let edited = send(
            "/doc/edits".into(),
            who(
                serde_json::json!({
                    "base_rev": base,
                    "edits": [{"anchor": anchor, "replacement": "ONE"}],
                }),
                "李雷",
            ),
        )
        .await;
        let saved = send(
            "/doc".into(),
            who(
                serde_json::json!({"content": "three\n", "base_rev": edited["rev_id"]}),
                "李雷",
            ),
        )
        .await;
        for rev in [&edited["rev_id"], &saved["rev_id"]] {
            let rev = store.read_revision(rev.as_str().unwrap()).unwrap();
            assert_eq!(rev.contributor, id);
        }
        let contributors = store.read_contributors().unwrap();
        let li = contributors.iter().find(|c| c.id == id).unwrap();
        assert_eq!(li.name, "李雷");

        fs::remove_dir_all(&root).unwrap();
    }

    /// An `[author]` in `config.toml` wins over the identity in the body.
    #[tokio::test]
    async fn test_configured_author_wins_over_body_identity() {
        use axum::http::Request;
        use tower::ServiceExt;

        let root = tmp_dir();
        let base = init_doc_with_revision(&root, "one\n\ntwo\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let mut config = store.read_config().unwrap();
        config.author = Some(verso_core::store::AuthorConfig {
            name: "Alice Example".to_string(),
            email: "alice@example.com".to_string(),
        });
        store.write_config(&config).unwrap();
        let router = build_router(edits_state(store.clone()));
        let send = |path: String, mut body: serde_json::Value| {
            let router = router.clone();
            body["author_name"] = serde_json::json!("Dana");
            body["author_email"] = serde_json::json!("dana@example.com");
            async move {
                let req = Request::post(format!("/api{path}"))
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap();
                let resp = router.oneshot(req).await.unwrap();
                assert!(resp.status().is_success(), "{path}: {}", resp.status());
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
            }
        };
        let alice = objects::compute_contributor_id("alice@example.com");
        let dana = objects::compute_contributor_id("dana@example.com");
        let anchor = edit_anchor("one\n\ntwo\n", &base, "one", "one");

        let comment = send("/comments".into(), serde_json::json!({"body": "hi"})).await;
        let suggestion = send(
            "/suggestions".into(),
            serde_json::json!({"replacement": "1", "anchor": anchor}),
        )
        .await;
        for item in [&comment, &suggestion] {
            assert_eq!(item["contributor"], alice);
            assert_eq!(item["contributor_name"], "Alice Example");
            assert_eq!(item["contributor_email"], "alice@example.com");
        }

        let cid = comment["id"].as_str().unwrap();
        let resolved = send(format!("/comments/{cid}/resolve"), serde_json::json!({})).await;
        assert_eq!(resolved["resolved_by"], alice);

        let sid = suggestion["id"].as_str().unwrap();
        let rejected = send(format!("/suggestions/{sid}/reject"), serde_json::json!({})).await;
        assert_eq!(rejected["rejected_by"], alice);

        let edited = send(
            "/doc/edits".into(),
            serde_json::json!({
                "base_rev": base,
                "edits": [{"anchor": anchor, "replacement": "ONE"}],
            }),
        )
        .await;
        let saved = send(
            "/doc".into(),
            serde_json::json!({"content": "three\n", "base_rev": edited["rev_id"]}),
        )
        .await;
        for rev in [&edited["rev_id"], &saved["rev_id"]] {
            let rev = store.read_revision(rev.as_str().unwrap()).unwrap();
            assert_eq!(rev.contributor, alice);
        }
        let contributors = store.read_contributors().unwrap();
        assert!(contributors.iter().any(|c| c.id == alice));
        assert!(!contributors.iter().any(|c| c.id == dana));

        fs::remove_dir_all(&root).unwrap();
    }

    /// POST `body` with the given headers; returns the status and JSON reply.
    async fn post_with_headers(
        router: &Router,
        path: &str,
        headers: &[(&str, &str)],
        body: &serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        use tower::ServiceExt;
        let mut req = axum::http::Request::post(path).header("Content-Type", "application/json");
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let req = req.body(axum::body::Body::from(body.to_string())).unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// `body` with `fields` added.
    fn with_fields(mut body: serde_json::Value, fields: &serde_json::Value) -> serde_json::Value {
        body.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        body
    }

    /// Make every kind of write under `api` with the given identity, and return
    /// the contributor ID each was recorded under. `one` and `two` are lines of
    /// the document.
    async fn write_everything(
        router: &Router,
        api: &str,
        base: &str,
        headers: &[(&str, &str)],
        fields: &serde_json::Value,
    ) -> Vec<(&'static str, String)> {
        let send = |path: String, body: serde_json::Value| async move {
            let body = with_fields(body, fields);
            let (status, json) =
                post_with_headers(router, &format!("{api}{path}"), headers, &body).await;
            assert!(status.is_success(), "{path}: {status} {json}");
            json
        };
        let who = |v: &serde_json::Value| v.as_str().unwrap().to_string();
        let anchor = |exact: &str, start: usize| {
            serde_json::json!({
                "rev": base, "start": start, "end": start + 3, "exact": exact,
                "prefix": "", "suffix": "",
            })
        };
        let mut got = Vec::new();

        let comment = send("/comments".into(), serde_json::json!({"body": "hi"})).await;
        got.push(("comment", who(&comment["contributor"])));
        let id = who(&comment["id"]);
        let reply = serde_json::json!({"body": "re", "thread_id": id, "parent_comment_id": id});
        let reply = send("/comments".into(), reply).await;
        got.push(("reply", who(&reply["contributor"])));
        let resolved = send(format!("/comments/{id}/resolve"), serde_json::json!({})).await;
        got.push(("resolve", who(&resolved["resolved_by"])));

        for (replacement, action, by) in [
            ("no", "reject", "rejected_by"),
            ("ONE", "accept", "accepted_by"),
        ] {
            let body = serde_json::json!({"replacement": replacement, "anchor": anchor("one", 0)});
            let suggestion = send("/suggestions".into(), body).await;
            got.push(("suggestion", who(&suggestion["contributor"])));
            let id = who(&suggestion["id"]);
            let reviewed = send(format!("/suggestions/{id}/{action}"), serde_json::json!({})).await;
            got.push((action, who(&reviewed[by])));
        }

        let edits = serde_json::json!({
            "base_rev": base, "edits": [{"anchor": anchor("two", 5), "replacement": "TWO"}],
        });
        let edited = send("/doc/edits".into(), edits).await;
        let save = serde_json::json!({"content": "three\n", "base_rev": edited["rev_id"]});
        let saved = send("/doc".into(), save).await;
        for (what, rev) in [("edits", &edited["rev_id"]), ("save", &saved["rev_id"])] {
            let req = axum::http::Request::get(format!("{api}/revisions/{}", who(rev)))
                .body(axum::body::Body::empty())
                .unwrap();
            let rev = fetch_json(router, req).await;
            got.push((what, who(&rev["contributor"])));
        }
        got
    }

    async fn fetch_json(
        router: &Router,
        req: axum::http::Request<axum::body::Body>,
    ) -> serde_json::Value {
        use tower::ServiceExt;
        let resp = router.clone().oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn get_contributors_json(router: &Router, api: &str) -> Vec<serde_json::Value> {
        let req = axum::http::Request::get(format!("{api}/contributors"))
            .body(axum::body::Body::empty())
            .unwrap();
        fetch_json(router, req).await.as_array().unwrap().clone()
    }

    /// Add `id` to `[author]`, as older versions did.
    fn save_contributor_id(store: &Store, id: Option<&str>) {
        let Some(id) = id else { return };
        let path = store.verso_dir().join("config.toml");
        let text = fs::read_to_string(&path).unwrap();
        let text = text.replace(
            "[author]\n",
            &format!("[author]\ncontributor_id = {id:?}\n"),
        );
        assert!(text.contains(id), "{text}");
        fs::write(path, text).unwrap();
    }

    /// A person and their agent are two contributors, however the agent is
    /// named. An `[author]` is who the agent acts for, and its email gives both
    /// IDs, whatever ID an older version saved.
    #[tokio::test]
    async fn test_agent_is_recorded_on_every_write() {
        let alice = objects::compute_contributor_id("alice@example.com");
        let claude = "fa72eac7a672613c";
        // (headers, body fields), all naming Alice's agent claude.
        let all = [
            ("X-Contributor-Name", "Alice"),
            ("X-Contributor-Email", "alice@example.com"),
            ("X-Contributor-Agent", "claude"),
        ];
        let body = |agent: &str| {
            serde_json::json!({
                "author_name": "Alice", "author_email": "alice@example.com",
                "author_agent": agent,
            })
        };
        let forms = [
            (&all[..], serde_json::json!({})),
            (&[][..], body("claude")),
            (&all[2..], body("someone-else")),
        ];
        let dana = serde_json::json!({"author_name": "Dana", "author_email": "dana@example.com"});
        let dana_agent = with_fields(dana.clone(), &serde_json::json!({"author_agent": "claude"}));
        let own = serde_json::json!({"author_name": "Alice", "author_email": "alice@example.com"});
        let mut cases = Vec::new();
        for (headers, fields) in forms {
            cases.push((None, headers, fields, own.clone(), alice.as_str()));
        }
        cases.push((
            Some(None),
            &[][..],
            dana_agent.clone(),
            dana.clone(),
            &alice,
        ));
        cases.push((
            Some(Some("0123456789abcdef")),
            &[][..],
            dana_agent,
            dana,
            &alice,
        ));

        for (config_id, headers, fields, own, person) in cases {
            let root = tmp_dir();
            let base = init_doc_with_revision(&root, "one\n\ntwo\n", "testuser");
            let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
            if let Some(id) = config_id {
                let mut config = store.read_config().unwrap();
                config.author = Some(verso_core::store::AuthorConfig {
                    name: "Alice".to_string(),
                    email: "alice@example.com".to_string(),
                });
                store.write_config(&config).unwrap();
                save_contributor_id(&store, id);
            }
            let router = build_router(edits_state(store.clone()));
            for (what, id) in write_everything(&router, "/api", &base, headers, &fields).await {
                assert_eq!(id, claude, "{what} {config_id:?} {headers:?}");
            }
            if config_id.is_some() {
                let req = axum::http::Request::get("/api/doc")
                    .body(axum::body::Body::empty())
                    .unwrap();
                assert_eq!(fetch_json(&router, req).await["author"]["id"], person);
            }
            let body = with_fields(serde_json::json!({"body": "me"}), &own);
            let (_, comment) = post_json(&router, "/api/comments", &body).await;
            assert_eq!(comment["contributor"], person);
            let contributors = get_contributors_json(&router, "/api").await;
            for expected in [
                serde_json::json!({"id": person, "name": "Alice", "email": "alice@example.com"}),
                serde_json::json!({
                    "id": claude, "name": "Alice", "email": "alice@example.com", "agent": "claude",
                }),
            ] {
                assert!(contributors.contains(&expected), "{contributors:?}");
            }
            fs::remove_dir_all(&root).unwrap();
        }
    }

    #[tokio::test]
    async fn test_malformed_identity_is_rejected_on_every_write() {
        let root = tmp_dir();
        let base = init_doc_with_revision(&root, "one\n\ntwo\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let router = build_router(edits_state(store.clone()));
        let before = store.read_contributors().unwrap();
        let anchor = edit_anchor("one\n\ntwo\n", &base, "one", "one");
        let body = serde_json::json!({
            "body": "hi", "replacement": "x", "content": "x\n", "base_rev": base,
            "anchor": anchor, "edits": [{"anchor": anchor, "replacement": "x"}],
        });
        let bad =
            serde_json::json!({"author_agent": "cla\nude", "author_email": "alice@example.com"});
        // Would hash to the ID of Alice's agent claude.
        let bad_email = serde_json::json!({"author_email": "alice@example.com\nclaude"});
        for path in [
            "/comments",
            "/comments/x/resolve",
            "/suggestions",
            "/suggestions/x/accept",
            "/suggestions/x/reject",
            "/doc/edits",
            "/doc",
        ] {
            for (headers, body, expected) in [
                (
                    &[][..],
                    with_fields(body.clone(), &bad),
                    "invalid agent name",
                ),
                (
                    &[][..],
                    with_fields(body.clone(), &bad_email),
                    "invalid email",
                ),
                (
                    &[("X-Contributor-Agent", "cla\tude")][..],
                    body.clone(),
                    "invalid agent name",
                ),
            ] {
                let (status, json) =
                    post_with_headers(&router, &format!("/api{path}"), headers, &body).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {json}");
                let error = json["error"].as_str().unwrap();
                assert!(error.starts_with(expected), "{path}: {error}");
            }
        }
        assert_eq!(store.read_head().unwrap().unwrap(), base);
        assert!(store.read_comments().unwrap().is_empty());
        assert_eq!(store.read_contributors().unwrap(), before);
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_an_author_with_a_blank_email_is_no_author() {
        for email in ["", " "] {
            let root = tmp_dir();
            init_doc_with_revision(&root, "one\n", "testuser");
            let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
            let mut config = store.read_config().unwrap();
            config.author = Some(verso_core::store::AuthorConfig {
                name: "Alice".to_string(),
                email: email.to_string(),
            });
            store.write_config(&config).unwrap();
            save_contributor_id(&store, Some("0123456789abcdef"));
            let before = store.read_contributors().unwrap();
            let router = build_router(edits_state(store.clone()));
            let req = axum::http::Request::get("/api/doc")
                .body(axum::body::Body::empty())
                .unwrap();
            assert!(fetch_json(&router, req).await["author"].is_null());
            let body = serde_json::json!({"body": "hi", "author_agent": "claude"});
            let (status, comment) = post_json(&router, "/api/comments", &body).await;
            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(comment["contributor"], "anonymous");
            assert_eq!(store.read_contributors().unwrap(), before);

            // The request's own identity is used, as without an `[author]`.
            let body = serde_json::json!({"body": "hi", "author_email": "dana@example.com"});
            let (_, comment) = post_json(&router, "/api/comments", &body).await;
            let dana = objects::compute_contributor_id("dana@example.com");
            assert_eq!(comment["contributor"], dana);
            fs::remove_dir_all(&root).unwrap();
        }
    }

    #[test]
    fn test_register_author_restores_a_dropped_agent() {
        let root = tmp_dir();
        init_doc(&root);
        let store = Store::open_for_file(&root.join("document.md")).unwrap();
        let author = |agent: Option<&str>| Contributor {
            id: "fa72eac7a672613c".to_string(),
            name: "Alice".to_string(),
            email: "alice@example.com".to_string(),
            agent: agent.map(str::to_string),
        };
        let register = |contributor: Contributor, is_configured| {
            let author = WriteAuthor {
                contributor,
                is_configured,
            };
            register_author(&store, &author).unwrap();
            store.read_contributors().unwrap()
        };
        // (registering, agent recorded afterwards)
        for (agent, recorded) in [
            (None, None),
            (Some("claude"), Some("claude")),
            (Some("Claude"), Some("claude")),
            (None, Some("claude")),
        ] {
            for is_configured in [false, true] {
                let known = register(author(agent), is_configured);
                assert_eq!(known, [author(recorded)]);
            }
        }
        let log = fs::read_to_string(store.verso_dir().join("contributors.jsonl")).unwrap();
        assert_eq!(log.lines().count(), 2, "{log}");

        // Only a configured author renames a known contributor.
        let renamed = |agent: Option<&str>| Contributor {
            name: "Alice B".to_string(),
            ..author(agent)
        };
        assert_eq!(register(renamed(None), false), [author(Some("claude"))]);
        assert_eq!(register(renamed(None), true), [renamed(Some("claude"))]);
        fs::remove_dir_all(&root).unwrap();
    }

    /// Clients that send only headers, and no body where none was needed.
    #[tokio::test]
    async fn test_identity_headers_still_work() {
        use axum::http::{HeaderValue, Request};
        use tower::ServiceExt;

        let root = tmp_dir();
        init_doc_with_revision(&root, "one\n\ntwo\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let router = build_router(edits_state(store.clone()));
        let send = |path: String, name: &'static [u8], body: &'static str| {
            let router = router.clone();
            async move {
                let mut req = Request::post(format!("/api{path}"))
                    .header("X-Contributor-Name", HeaderValue::from_bytes(name).unwrap())
                    .header("X-Contributor-Email", "jose@example.com");
                if !body.is_empty() {
                    req = req.header("Content-Type", "application/json");
                }
                let resp = router
                    .oneshot(req.body(axum::body::Body::from(body)).unwrap())
                    .await
                    .unwrap();
                assert!(resp.status().is_success(), "{path}: {}", resp.status());
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
            }
        };
        let id = verso_core::objects::compute_contributor_id("jose@example.com");
        for (sent, stored, body) in [
            (&b"Jose"[..], "Jose", r#"{"body":"a"}"#),
            (&b"Jos\xe9"[..], "José", r#"{"body":"b"}"#),
        ] {
            let comment = send("/comments".into(), sent, body).await;
            assert_eq!(comment["contributor_name"], stored);
            assert_eq!(comment["contributor"], id);
            let cid = comment["id"].as_str().unwrap();
            let resolved = send(format!("/comments/{cid}/resolve"), sent, "").await;
            assert_eq!(resolved["resolved_by"], id);
        }

        fs::remove_dir_all(&root).unwrap();
    }

    /// Accept and reject record who did it: from the body, from headers, or
    /// anonymous when neither is sent.
    #[tokio::test]
    async fn test_accept_and_reject_record_the_reviewer() {
        use axum::http::Request;
        use tower::ServiceExt;

        let body =
            r#"{"author_name":"李雷","author_email":"li@example.com","reason":" off topic "}"#;
        let li = objects::compute_contributor_id("li@example.com");
        let jo = objects::compute_contributor_id("jo@example.com");
        for (body, header, who, reason) in [
            (body, None, li.as_str(), Some("off topic")),
            ("", Some("jo@example.com"), jo.as_str(), None),
            ("", None, "anonymous", None),
        ] {
            let root = tmp_dir();
            let base = init_doc_with_revision(&root, "one\n\ntwo\n", "testuser");
            let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
            // Legacy records, without the review fields.
            for (id, exact) in [
                ("aaaaaaaaaaaaaaaa", "one"),
                ("bbbbbbbbbbbbbbbb", "one"),
                ("cccccccccccccccc", "two"),
            ] {
                let record = serde_json::json!({
                    "id": id, "type": "suggestion", "contributor": "testuser",
                    "created_at": "2025-01-01T00:00:00.000Z",
                    "last_modified": "2025-01-01T00:00:00.000Z",
                    "anchor": edit_anchor("one\n\ntwo\n", &base, exact, exact),
                    "replacement": "new", "status": "pending",
                    "applied_at": null, "applied_in_rev": null,
                });
                store.append_comment(&record.to_string()).unwrap();
            }
            let router = build_router(edits_state(store.clone()));
            let send = |path: &str, body: &'static str| {
                let mut req = Request::post(format!("/api/suggestions/{path}"));
                if !body.is_empty() {
                    req = req.header("Content-Type", "application/json");
                }
                if let Some(email) = header {
                    req = req.header("X-Contributor-Email", email);
                }
                let req = req.body(axum::body::Body::from(body)).unwrap();
                let router = router.clone();
                async move { router.oneshot(req).await.unwrap().status() }
            };
            for action in ["accept", "reject"] {
                let status = send(&format!("cccccccccccccccc/{action}"), "{").await;
                assert_eq!(status, StatusCode::BAD_REQUEST);
            }
            let status = send("cccccccccccccccc/reject", body).await;
            assert_eq!(status, StatusCode::OK);
            let status = send("aaaaaaaaaaaaaaaa/accept", body).await;
            assert_eq!(status, StatusCode::OK);

            let all = store.read_comments().unwrap();
            let get = |id: &str| all.iter().find(|s| s["id"] == id).unwrap();
            let rejected = get("cccccccccccccccc");
            assert_eq!(rejected["status"], "rejected");
            assert_eq!(rejected["rejected_by"], who);
            assert_eq!(rejected["rejection_reason"].as_str(), reason);
            assert!(rejected["accepted_by"].is_null());
            let accepted = get("aaaaaaaaaaaaaaaa");
            assert_eq!(accepted["status"], "accepted");
            assert_eq!(accepted["accepted_by"], who);
            assert!(accepted["rejected_by"].is_null());
            assert!(accepted["rejection_reason"].is_null());
            // The revision is still the suggestion author's.
            let rev = store
                .read_revision(accepted["applied_in_rev"].as_str().unwrap())
                .unwrap();
            assert_eq!(rev.contributor, "testuser");
            let overlapping = get("bbbbbbbbbbbbbbbb");
            assert_eq!(overlapping["status"], "not_applicable");
            for field in ["accepted_by", "rejected_by", "rejection_reason"] {
                assert!(overlapping[field].is_null(), "{field}");
            }
            // A push that has a record for `anonymous` is rejected.
            let contributors = store.read_contributors().unwrap();
            let registered = contributors.iter().any(|c| c.id == who);
            assert_eq!(registered, who != "anonymous");

            fs::remove_dir_all(&root).unwrap();
        }
    }

    #[tokio::test]
    async fn test_accept_that_cannot_record_the_reviewer_changes_nothing() {
        let root = tmp_dir();
        let base = init_doc_with_revision(&root, "one\n\ntwo\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let record = serde_json::json!({
            "id": "aaaaaaaaaaaaaaaa", "type": "suggestion", "contributor": "testuser",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": edit_anchor("one\n\ntwo\n", &base, "one", "one"),
            "replacement": "new", "status": "pending",
            "applied_at": null, "applied_in_rev": null,
        });
        store.append_comment(&record.to_string()).unwrap();
        fs::write(store.verso_dir().join("contributors.jsonl"), "{\n").unwrap();
        let router = build_router(edits_state(store.clone()));

        let (status, _) = post_json(
            &router,
            "/api/suggestions/aaaaaaaaaaaaaaaa/accept",
            &serde_json::json!({"author_email": "dana@example.com"}),
        )
        .await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(store.read_head().unwrap().unwrap(), base);
        assert_eq!(store.read_working_copy().unwrap(), "one\n\ntwo\n");
        assert_eq!(store.read_comments().unwrap()[0]["status"], "pending");

        fs::remove_dir_all(&root).unwrap();
    }

    /// An unreadable config.toml may name an `[author]`, so a review must fail
    /// rather than be recorded under the identity in the request.
    #[tokio::test]
    async fn test_reviews_fail_when_the_config_is_unreadable() {
        let root = tmp_dir();
        let base = init_doc_with_revision(&root, "one\n\ntwo\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let router = build_router(edits_state(store.clone()));
        let (_, comment) =
            post_json(&router, "/api/comments", &serde_json::json!({"body": "hi"})).await;
        let (_, suggestion) = post_json(
            &router,
            "/api/suggestions",
            &serde_json::json!({
                "replacement": "new",
                "anchor": edit_anchor("one\n\ntwo\n", &base, "one", "one"),
            }),
        )
        .await;
        let (cid, sid) = (
            comment["id"].as_str().unwrap(),
            suggestion["id"].as_str().unwrap(),
        );
        let before = store.read_comments().unwrap();
        fs::write(store.verso_dir().join("config.toml"), "[author\n").unwrap();

        for path in [
            format!("/api/suggestions/{sid}/accept"),
            format!("/api/suggestions/{sid}/reject"),
            format!("/api/comments/{cid}/resolve"),
        ] {
            for who in [
                serde_json::json!({"author_email": "dana@example.com"}),
                serde_json::json!({}),
            ] {
                let (status, _) = post_json(&router, &path, &who).await;
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
            }
        }
        assert_eq!(store.read_head().unwrap().unwrap(), base);
        assert_eq!(store.read_working_copy().unwrap(), "one\n\ntwo\n");
        assert_eq!(store.read_comments().unwrap(), before);

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn test_anonymous_comments_and_suggestions_register_no_contributor() {
        let root = tmp_dir();
        let base = init_doc_with_revision(&root, "one\n\ntwo\n", "testuser");
        let store = Arc::new(Store::open_for_file(&root.join("document.md")).unwrap());
        let before = store.read_contributors().unwrap();
        let router = build_router(edits_state(store.clone()));
        for (path, body) in [
            ("/api/comments", serde_json::json!({"body": "hi"})),
            (
                "/api/suggestions",
                serde_json::json!({
                    "replacement": "new",
                    "anchor": edit_anchor("one\n\ntwo\n", &base, "one", "one"),
                }),
            ),
        ] {
            let (status, item) = post_json(&router, path, &body).await;
            assert_eq!(status, StatusCode::CREATED, "{path}: {item}");
            assert_eq!(item["contributor"], "anonymous");
        }
        assert_eq!(store.read_contributors().unwrap(), before);

        fs::remove_dir_all(&root).unwrap();
    }

    /// A document that is served, with a suggestion that was rejected.
    struct RejectedSuggestion {
        root: tempfile::TempDir,
        store: Arc<Store>,
        router: Router,
        path: String,
    }

    impl RejectedSuggestion {
        /// Ann, or who `author` says, suggests to replace the first `exact` in `text` with
        /// `new`, and Bob rejects it.
        async fn new(text: &str, exact: &str, new: &str, author: serde_json::Value) -> Self {
            let doc = Self::pending(text, exact, new, author).await;
            doc.reject().await;
            doc
        }

        /// Like `new`, but not rejected yet.
        async fn pending(text: &str, exact: &str, new: &str, author: serde_json::Value) -> Self {
            let root = tempfile::tempdir().unwrap();
            let base = init_doc_with_revision(root.path(), text, "testuser");
            let store = Arc::new(Store::open_for_file(&root.path().join("document.md")).unwrap());
            let router = build_router(edits_state(store.clone()));
            let start = text[..text.find(exact).unwrap()].chars().count();
            let end = start + exact.chars().count();
            let mut body = author;
            body["anchor"] =
                serde_json::json!(verso_core::anchor::build_anchor(text, &base, start, end));
            body["replacement"] = serde_json::json!(new);
            let (status, made) = post_json(&router, "/api/suggestions", &body).await;
            assert_eq!(status, StatusCode::CREATED, "{made}");
            let path = format!("/api/suggestions/{}", made["id"].as_str().unwrap());
            RejectedSuggestion {
                root,
                store,
                router,
                path,
            }
        }

        async fn reject(&self) {
            let mut bob = who("bob@example.com", None);
            bob["reason"] = serde_json::json!("no");
            let path = format!("{}/reject", self.path);
            let (status, _) = post_json(&self.router, &path, &bob).await;
            assert_eq!(status, StatusCode::OK);
        }

        fn stored(&self) -> serde_json::Value {
            self.store.read_comments().unwrap().remove(0)
        }

        async fn commit(&self, text: &str) {
            let head = self.store.read_head().unwrap();
            let body = serde_json::json!({"content": text, "base_rev": head});
            let (status, saved) = post_json(&self.router, "/api/doc", &body).await;
            assert_eq!(status, StatusCode::OK, "{saved}");
        }

        async fn undo(&self, who: serde_json::Value) -> (StatusCode, serde_json::Value) {
            post_json(&self.router, &format!("{}/accept", self.path), &who).await
        }

        /// Nothing changes if `who` tries to undo it. Returns the reason.
        async fn assert_refused(&self, who: serde_json::Value, expected: StatusCode) -> String {
            let state = || {
                (
                    self.store.read_comments().unwrap(),
                    self.store.read_contributors().unwrap(),
                    self.store.read_head().unwrap(),
                    self.store.read_working_copy().unwrap(),
                )
            };
            let before = state();
            let (status, body) = self.undo(who.clone()).await;
            assert_eq!(status, expected, "{who}: {body}");
            assert_eq!(state(), before);
            body["error"].as_str().unwrap().to_string()
        }
    }

    fn who(email: &str, agent: Option<&str>) -> serde_json::Value {
        serde_json::json!({"author_email": email, "author_agent": agent})
    }

    fn ann() -> serde_json::Value {
        who("ann@example.com", None)
    }

    #[tokio::test]
    async fn test_undo_accepts_a_rejected_suggestion() {
        // With HEAD where it was, and after the text has moved in later commits.
        for commits in [
            &[][..],
            &[
                "New 🧦.\n\nThe cost is 10.\n",
                "New 🧦.\n\nMore.\n\nThe cost is 10.\n",
            ],
        ] {
            let doc = RejectedSuggestion::new("The cost is 10.\n", "10", "20", ann()).await;
            let rejected = doc.stored();
            assert_eq!(rejected["status"], "rejected");
            assert_eq!(rejected["rejection_reason"], "no");
            for text in commits {
                doc.commit(text).await;
                assert_eq!(doc.stored(), rejected, "it isn't re-anchored");
            }
            let head = doc.store.read_head().unwrap().unwrap();
            let before = doc.store.read_working_copy().unwrap();

            let (status, accepted) = doc.undo(ann()).await;
            assert_eq!(status, StatusCode::OK, "{accepted}");
            assert_eq!(accepted, doc.stored());
            assert_eq!(accepted["status"], "accepted");
            assert_eq!(
                accepted["accepted_by"],
                objects::compute_contributor_id("ann@example.com")
            );
            for field in ["rejected_by", "rejection_reason"] {
                assert_eq!(accepted.get(field), Some(&serde_json::Value::Null));
            }
            assert!(accepted["last_modified"].as_str() > rejected["last_modified"].as_str());
            // The anchor is for the text it was applied to, as for a pending one.
            let anchor: Anchor = serde_json::from_value(accepted["anchor"].clone()).unwrap();
            assert_eq!(anchor.rev, head);
            assert!(verso_core::reanchor::anchor_holds_exact(&before, &anchor));

            let expected = before.replace("10", "20");
            assert_eq!(doc.store.read_working_copy().unwrap(), expected);
            let now = doc.store.read_head().unwrap().unwrap();
            assert_eq!(accepted["applied_in_rev"], now);
            assert_eq!(doc.store.read_revision(&now).unwrap().parents, [head]);
            // Not a second time.
            let reason = doc.assert_refused(ann(), StatusCode::CONFLICT).await;
            assert_eq!(reason, "suggestion was already accepted");
        }
    }

    /// The text was wrapped differently while the suggestion was pending, so its anchor
    /// has other whitespace than its revision.
    #[tokio::test]
    async fn test_undo_accepts_a_suggestion_that_was_wrapped_before_the_rejection() {
        let doc =
            RejectedSuggestion::pending("The quick fox ran.\n", "quick fox", "cat", ann()).await;
        let wrapped = "The quick\nfox ran.\n";
        doc.commit(wrapped).await;
        let anchor = &doc.stored()["anchor"];
        assert_eq!(anchor["rev"], doc.store.read_head().unwrap().unwrap());
        assert_eq!(anchor["exact"], "quick fox");
        doc.reject().await;
        doc.commit(&format!("{wrapped}\nMore.\n")).await;
        let (status, body) = doc.undo(ann()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let now = doc.store.read_working_copy().unwrap();
        assert_eq!(now, "The cat ran.\n\nMore.\n");
    }

    #[tokio::test]
    async fn test_only_its_author_can_undo_a_rejected_suggestion() {
        let agent = |name| who("ann@example.com", Some(name));
        let anonymous = || serde_json::json!({});
        // A person and their agents are the same author.
        for (author, sender, is_author) in [
            (ann(), who("Ann@Example.com", None), true),
            (ann(), agent("claude"), true),
            (agent("claude"), ann(), true),
            (agent("claude"), agent("other"), true),
            (ann(), who("bob@example.com", None), false),
            (
                agent("claude"),
                who("bob@example.com", Some("claude")),
                false,
            ),
            (ann(), anonymous(), false),
            (ann(), serde_json::json!({"author_name": "Ann"}), false),
            // Anybody could have made it.
            (anonymous(), anonymous(), false),
            (anonymous(), ann(), false),
        ] {
            let doc = RejectedSuggestion::new("one\n", "one", "two", author.clone()).await;
            if is_author {
                let (status, body) = doc.undo(sender.clone()).await;
                assert_eq!(status, StatusCode::OK, "{author} {sender}: {body}");
            } else {
                let reason = doc.assert_refused(sender, StatusCode::FORBIDDEN).await;
                assert!(reason.contains("only its author"), "{reason}");
            }
        }

        // Every write is by the `[author]` in the document's config.toml, if it has one.
        let doc = RejectedSuggestion::new("one\n", "one", "two", ann()).await;
        let config = doc.store.verso_dir().join("config.toml");
        let configured = |email: &str| {
            let author = format!("\n[author]\nname = \"A\"\nemail = \"{email}\"\n");
            fs::write(&config, format!("spec_version = \"1.0\"\n{author}")).unwrap();
        };
        configured("bob@example.com");
        doc.assert_refused(ann(), StatusCode::FORBIDDEN).await;
        // One with a blank email is no author.
        configured("");
        doc.assert_refused(anonymous(), StatusCode::FORBIDDEN).await;
        configured("ann@example.com");
        assert_eq!(doc.undo(anonymous()).await.0, StatusCode::OK);
    }

    /// Suggestions from elsewhere can have a `contributor_email`, but it is only for display.
    #[tokio::test]
    async fn test_undo_goes_by_the_registered_author() {
        let agent = who("ann@example.com", Some("claude"));
        let id = |doc: &RejectedSuggestion| doc.stored()["contributor"].clone();
        for (author, email, expected) in [
            ("anonymous", Some("ann@example.com"), StatusCode::FORBIDDEN),
            (
                "0123456789abcdef",
                Some("ann@example.com"),
                StatusCode::FORBIDDEN,
            ),
            ("registered", None, StatusCode::OK),
            ("registered", Some("bob@example.com"), StatusCode::OK),
        ] {
            let doc = RejectedSuggestion::new("one\n", "one", "two", agent.clone()).await;
            let mut imported = doc.stored();
            imported["contributor"] = match author {
                "registered" => id(&doc),
                other => serde_json::json!(other),
            };
            imported["contributor_email"] = serde_json::json!(email);
            doc.store.append_comment(&imported.to_string()).unwrap();
            if expected == StatusCode::OK {
                let (status, body) = doc.undo(ann()).await;
                assert_eq!(status, expected, "{body}");
            } else {
                doc.assert_refused(ann(), expected).await;
            }
        }
    }

    /// The editor makes anchors on the file, so their offsets can be for CRLF.
    #[tokio::test]
    async fn test_undo_records_the_anchor_for_the_committed_text() {
        let doc = RejectedSuggestion::new("Cat\n\nFox\n", "Fox", "Dog", ann()).await;
        let raw = "Cat\r\n\r\nFox\r\n";
        fs::write(doc.store.working_copy_path(), raw).unwrap();
        let mut on_file = doc.stored();
        let head = doc.store.read_head().unwrap().unwrap();
        let anchor = verso_core::anchor::build_anchor(raw, &head, 7, 10);
        on_file["anchor"] = serde_json::json!(anchor);
        on_file["anchor"]["x_other"] = serde_json::json!("kept");
        doc.store.append_comment(&on_file.to_string()).unwrap();
        let (status, accepted) = doc.undo(ann()).await;
        assert_eq!(status, StatusCode::OK, "{accepted}");
        let anchor = &doc.stored()["anchor"];
        assert_eq!((&anchor["start"], &anchor["end"]), (&5.into(), &8.into()));
        assert_eq!(anchor["x_other"], "kept");
        assert_eq!(doc.store.read_working_copy().unwrap(), "Cat\n\nDog\n");
    }

    #[tokio::test]
    async fn test_undo_does_not_commit_an_image_that_changes_meanwhile() {
        let text = "The cost is 10.\n\n![](assets/a.png)\n";
        let doc = RejectedSuggestion::new(text, "10", "20", ann()).await;
        let image = doc.root.path().join("assets/a.png");
        fs::create_dir(image.parent().unwrap()).unwrap();
        fs::write(&image, "1").unwrap();
        doc.commit(&format!("{text}\nMore.\n")).await;
        let changed = image.clone();
        let edit =
            crate::ops::outside_edit::before_each_write(move |_| fs::write(&changed, "2").unwrap());
        let reason = doc.assert_refused(ann(), StatusCode::CONFLICT).await;
        assert!(reason.contains("assets have uncommitted"), "{reason}");
        drop(edit);
        fs::write(&image, "1").unwrap();
        assert_eq!(doc.undo(ann()).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn test_undo_never_replaces_other_text() {
        let text = "The cost is 10.\n\nMore.\n";
        for (commits, why) in [
            // It was edited.
            (&["The cost is 12.\n\nMore.\n"][..], "no longer in"),
            (&["The cost is 100.\n\nMore.\n"], "was edited"),
            // There is a second copy.
            (
                &["The cost is 10.\n\nMore.\n\nThe cost is 10.\n"],
                "more than once",
            ),
            // Only the copy is left.
            (
                &[
                    "The cost is 10.\n\nMore.\n\nThe cost is 10.\n",
                    "More.\n\nThe cost is 10.\n",
                ],
                "may be a copy",
            ),
            (
                &[
                    "The cost is 10.\n\nNew.\n\nThe cost is 10.\n\nMore.\n",
                    "New.\n\nThe cost is 10.\n\nMore.\n",
                ],
                "may be a copy",
            ),
            // It was edited, and there is another one now.
            (
                &[
                    "The cost is 12.\n\nMore.\n",
                    "The cost is 12.\n\nThe cost is 10.\n\nMore.\n",
                ],
                "was edited",
            ),
        ] {
            let doc = RejectedSuggestion::new(text, "10", "20", ann()).await;
            for commit in commits {
                doc.commit(commit).await;
            }
            let reason = doc.assert_refused(ann(), StatusCode::CONFLICT).await;
            assert!(reason.contains(why), "{commits:?}: {reason}");

            // It isn't certain either once all is as it was: that can be other text.
            doc.commit(text).await;
            doc.assert_refused(ann(), StatusCode::CONFLICT).await;
        }
    }

    /// The state of an anchor is for the revision that the anchor names.
    #[tokio::test]
    async fn test_undo_goes_by_the_anchor_state_if_it_is_for_head() {
        let doc = RejectedSuggestion::new("Cost: $100\n", "10", "20", ann()).await;
        let mut stale = doc.stored();
        stale["anchor_state"] = serde_json::json!("stale");
        doc.store.append_comment(&stale.to_string()).unwrap();
        let reason = doc.assert_refused(ann(), StatusCode::CONFLICT).await;
        assert!(reason.contains("is stale"), "{reason}");
    }

    #[tokio::test]
    async fn test_undo_is_refused_while_there_are_uncommitted_changes() {
        let text = "The cost is 10.\n\n![](assets/a.png)\n";
        let doc = RejectedSuggestion::new(text, "10", "20", ann()).await;
        let file = doc.root.path().join("document.md");
        fs::write(&file, format!("{text}\nMine.\n")).unwrap();
        let reason = doc.assert_refused(ann(), StatusCode::CONFLICT).await;
        assert!(reason.contains("uncommitted changes"), "{reason}");
        // An image that the document shows would be committed too.
        fs::write(&file, text).unwrap();
        let assets = doc.root.path().join("assets");
        fs::create_dir(&assets).unwrap();
        fs::write(assets.join("a.png"), "png").unwrap();
        let reason = doc.assert_refused(ann(), StatusCode::CONFLICT).await;
        assert!(reason.contains("assets have uncommitted"), "{reason}");

        // Other line endings aren't a change.
        fs::remove_file(assets.join("a.png")).unwrap();
        fs::write(&file, text.replace('\n', "\r\n")).unwrap();
        let (status, body) = doc.undo(ann()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let now = doc.store.read_working_copy().unwrap();
        assert_eq!(now, text.replace("10", "20"));
    }

    /// If the file is edited meanwhile, there are uncommitted changes after all.
    #[tokio::test]
    async fn test_undo_is_refused_if_the_file_is_edited_meanwhile() {
        let doc = RejectedSuggestion::new("one\n", "one", "two", ann()).await;
        let state = || {
            (
                doc.store.read_comments().unwrap(),
                doc.store.read_head().unwrap(),
            )
        };
        let before = state();
        let _edit = crate::ops::outside_edit::before_next_write("one\n\nMine.\n");
        let (status, body) = doc.undo(ann()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let reason = body["error"].as_str().unwrap();
        assert!(reason.contains("uncommitted changes"), "{reason}");
        assert_eq!(state(), before);
        let now = doc.store.read_working_copy().unwrap();
        assert_eq!(now, "one\n\nMine.\n");
    }

    /// The anchor can name any revision, as the client or a sync server sent it.
    #[tokio::test]
    async fn test_undo_is_refused_if_the_revision_of_its_anchor_is_not_here() {
        for rev in ["f".repeat(64), "../../HEAD".into(), String::new()] {
            let doc = RejectedSuggestion::new("one\n", "one", "two", ann()).await;
            let mut other = doc.stored();
            other["anchor"]["rev"] = serde_json::json!(rev);
            doc.store.append_comment(&other.to_string()).unwrap();
            let reason = doc.assert_refused(ann(), StatusCode::CONFLICT).await;
            assert!(reason.contains("aren't here"), "{rev}: {reason}");
        }
    }

    #[tokio::test]
    async fn test_undo_is_refused_if_a_revision_since_can_not_be_read() {
        let doc = RejectedSuggestion::new("one\n", "one", "two", ann()).await;
        doc.commit("one\n\nMore.\n").await;
        let between = doc.store.read_head().unwrap().unwrap();
        doc.commit("one\n\nMore, edited.\n").await;
        let object = doc.store.verso_dir().join("objects").join(between);
        let revision = fs::read(&object).unwrap();
        fs::write(&object, "no revision").unwrap();
        let reason = doc.assert_refused(ann(), StatusCode::CONFLICT).await;
        assert!(reason.contains("can't be read"), "{reason}");
        fs::write(&object, revision).unwrap();
        assert_eq!(doc.undo(ann()).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn test_undo_closes_pending_suggestions_on_the_same_text() {
        let text = "The cost is 10.\n\nMore.\n";
        let doc = RejectedSuggestion::new(text, "10", "20", ann()).await;
        doc.commit("New.\n\nThe cost is 10.\n\nMore.\n").await;
        let (now, head) = (
            doc.store.read_working_copy().unwrap(),
            doc.store.read_head().unwrap().unwrap(),
        );
        for (exact, status) in [("is 10", "not_applicable"), ("More", "pending")] {
            let start = now.find(exact).unwrap();
            let anchor = verso_core::anchor::build_anchor(&now, &head, start, start + exact.len());
            let mut body = who("bob@example.com", None);
            body["anchor"] = serde_json::json!(anchor);
            body["replacement"] = serde_json::json!(status);
            let (made, _) = post_json(&doc.router, "/api/suggestions", &body).await;
            assert_eq!(made, StatusCode::CREATED);
        }
        let (status, body) = doc.undo(ann()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for other in &doc.store.read_comments().unwrap()[1..] {
            assert_eq!(other["status"], other["replacement"], "{other}");
        }
    }

    #[tokio::test]
    async fn test_only_rejected_suggestions_can_be_undone() {
        for (status, why) in [
            ("accepted", "already accepted"),
            ("not_applicable", "no longer applies"),
        ] {
            let doc = RejectedSuggestion::new("one\n", "one", "two", ann()).await;
            let mut decided = doc.stored();
            decided["status"] = serde_json::json!(status);
            doc.store.append_comment(&decided.to_string()).unwrap();
            let reason = doc.assert_refused(ann(), StatusCode::CONFLICT).await;
            assert!(reason.contains(why), "{reason}");
        }
        // Nor can one be rejected again, by its author either.
        let doc = RejectedSuggestion::new("one\n", "one", "two", ann()).await;
        let path = format!("{}/reject", doc.path);
        let (status, body) = post_json(&doc.router, &path, &ann()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_undo_through_the_daemon() {
        let mut doc = RejectedSuggestion::new("one\n", "one", "two", ann()).await;
        let registry = DocRegistry::daemon();
        let file = doc.root.path().join("document.md");
        let store = Store::open_for_file(&file).unwrap();
        registry.add_indexed("abcdefghijkl", &file.to_string_lossy(), store);
        doc.router = build_router(registry);
        doc.path = format!("/d/abcdefghijkl{}", doc.path);
        doc.assert_refused(who("bob@example.com", None), StatusCode::FORBIDDEN)
            .await;
        let (status, body) = doc.undo(ann()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(doc.store.read_working_copy().unwrap(), "two\n");
    }
}
