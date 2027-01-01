//! The daemon's background sync: decides which documents to sync, and when.
//! How one is synced is in [`crate::sync`].
//!
//! - **Local changes** reach it through [`crate::catalog`], which notices
//!   writes by commands (they record the document in `state.db`), by the
//!   daemon's own routes, and in the store directories of Active documents,
//!   watched here.
//! - **Remote changes** to Active documents arrive on a WebSocket to each
//!   document's `/d/{doc_id}/api/ws`, which only says that something changed.
//!   While it is down, the remote is asked every [`Timing::poll`]. All other
//!   documents with a remote are asked about in a **sweep**, every
//!   [`Timing::sweep`], at startup, and when the machine wakes up.
//!
//! Asking is a `documentSyncStates` query for up to [`MAX_BATCH`] documents
//! (protocol §3.2). Only those that differ from the local copy are synced.
//! So the change a sync itself makes, here or on the remote, starts no other.
//!
//! Remotes that were never used from this machine aren't contacted, and nothing
//! is uploaded before the user agreed to it ([`crate::consent`]).
//!
//! A sync that fails is tried again by [`Timing::poll`], less and less often.
//! A document that is excluded or archived, or no longer on disk, isn't.

use anyhow::{Context, Result};
use futures_util::{Stream, StreamExt};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{Notify, Semaphore};
use tokio_tungstenite::tungstenite::{self, handshake, protocol::Role};
use tokio_tungstenite::WebSocketStream;
use verso_core::store::Store;

use crate::catalog::{is_held, Catalog, Matched, Stamp};
use crate::cli;
use crate::index;
use crate::remote_api;
use crate::serve::{redact_url_userinfo, spawn_blocking, DocRegistry, DocRuntime};
use crate::sync::{
    describe_discarded, needs_sync, LastSync, LocalState, RemoteState, SyncRequest, SyncState,
    SyncTarget, Syncer,
};
use crate::watch::{is_store_noise, DirWatch};

/// The most IDs in one `documentSyncStates` query. Servers accept at least
/// this many.
const MAX_BATCH: usize = 100;
/// How many documents sync at once, not counting ones the user asked for.
const MAX_SYNCS: usize = 4;
/// How many documents to ask servers about at once, one by one.
const MAX_QUERIES: usize = 8;
/// How long a remote may take to answer a query or a handshake.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a socket may be silent. The hosted server pings every 30 seconds.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(100);
/// How often to look whether the machine was asleep.
const CLOCK_INTERVAL: Duration = Duration::from_secs(10);
/// The longest a failing document waits for another try.
const MAX_BACKOFF: Duration = Duration::from_secs(3600);

/// The most characters of an error to log and show.
const MAX_ERROR: usize = 500;

/// How often things happen. Tests have their own.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timing {
    /// How often to ask about Active documents without a socket, and try
    /// failed syncs again.
    pub(crate) poll: Duration,
    /// How often to ask about every document. Up to a quarter more is added.
    pub(crate) sweep: Duration,
    /// How long to collect changes before asking the remote about them.
    pub(crate) debounce: Duration,
    /// The first and the longest wait before opening a socket again.
    pub(crate) reconnect: (Duration, Duration),
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            poll: Duration::from_secs(60),
            sweep: Duration::from_secs(12 * 60),
            debounce: Duration::from_millis(250),
            reconnect: (Duration::from_secs(1), Duration::from_secs(300)),
        }
    }
}

/// An Active document.
struct Followed {
    path: String,
    /// The files' state when they were last looked at for changes.
    stamp: Option<Stamp>,
    /// Whether it couldn't be read then. `poll` has it tried again.
    is_unread: bool,
    /// `None` if the store directory can't be watched.
    watch: Option<DirWatch>,
    listener: Option<Listener>,
}

/// The task that keeps a socket to a document's remote open. Dropping this
/// stops it.
struct Listener {
    target: SyncTarget,
    is_connected: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A document whose last try failed.
struct Failure {
    /// Syncs that failed in a row.
    count: u32,
    retry_at: Instant,
    /// What it tried to sync, if it got that far, and the remote then, if
    /// that was known.
    local: Option<LocalState>,
    remote: Option<RemoteState>,
}

pub(crate) struct Coordinator {
    registry: Arc<DocRegistry>,
    catalog: Arc<Catalog>,
    syncer: Syncer,
    timing: Timing,
    followed: Mutex<HashMap<String, Followed>>,
    /// The documents that could be synced at the last [`Self::follow`], and
    /// whether they could be uploaded.
    seen: Mutex<Option<HashMap<String, bool>>>,
    /// Background syncs that are running or waiting to, and whether something
    /// changed since they were started.
    jobs: Mutex<HashMap<String, bool>>,
    failures: Mutex<HashMap<String, Failure>>,
    /// Documents to ask their remotes about.
    to_check: Mutex<HashSet<String>>,
    check_soon: Notify,
    /// Signalled after the machine was asleep.
    woke: Notify,
    permits: Semaphore,
    /// When a server that left a document out of its answer was asked whether it
    /// was deleted, by server and document ID. Not again until the next sweep.
    asked_if_deleted: Mutex<HashMap<(String, String), Instant>>,
    /// For those questions.
    queries: Semaphore,
    /// Problems already logged, by what they are about.
    logged: Mutex<HashMap<String, String>>,
}

impl Coordinator {
    pub(crate) fn new(catalog: Arc<Catalog>, registry: Arc<DocRegistry>, timing: Timing) -> Self {
        Coordinator {
            registry,
            catalog,
            syncer: Syncer::default(),
            timing,
            followed: Mutex::default(),
            seen: Mutex::default(),
            jobs: Mutex::default(),
            failures: Mutex::default(),
            to_check: Mutex::default(),
            check_soon: Notify::new(),
            woke: Notify::new(),
            permits: Semaphore::new(MAX_SYNCS),
            asked_if_deleted: Mutex::default(),
            queries: Semaphore::new(MAX_QUERIES),
            logged: Mutex::default(),
        }
    }

    /// Keep documents in sync for as long as the process runs.
    pub(crate) fn start(self: &Arc<Self>) {
        tokio::spawn(self.clone().watch_stores());
        tokio::spawn(self.clone().watch_clock());
        tokio::spawn(self.clone().run());
    }

    /// The last sync of the document `id` that finished.
    pub(crate) fn last(&self, id: &str) -> Option<LastSync> {
        self.syncer.last(id)
    }

    /// How many documents are kept in sync as they change.
    pub(crate) fn followed_count(&self) -> usize {
        self.followed.lock().unwrap().len()
    }

    /// Sync the document `id` now, as the user asked.
    pub(crate) async fn sync_now(self: &Arc<Self>, id: &str) -> Result<LastSync> {
        let doc = self.doc(id).await.context("document not found")?;
        // On its own, so it finishes even if whoever asked goes away.
        let (this, id) = (self.clone(), id.to_string());
        let key = id.clone();
        let sync = tokio::spawn(async move { this.sync(&key, &doc, None, false).await });
        sync.await.unwrap_or_else(|e| {
            self.catalog.sync_failed(&id, "the sync stopped".into());
            Err(e).context("the sync stopped")
        })
    }

    /// Start syncing every Active document, and ask about all others.
    pub(crate) fn sync_all(self: &Arc<Self>) {
        // The user asked, so nothing waits for its next try.
        self.failures.lock().unwrap().clear();
        for doc in self.catalog.syncable() {
            if doc.is_active {
                self.request_sync(&doc.id, None);
            } else {
                self.request_check(&doc.id);
            }
        }
    }

    async fn doc(&self, id: &str) -> Option<Arc<DocRuntime>> {
        if self.registry.get(id).is_none() {
            // It may have been added to the index just now.
            let registry = self.registry.clone();
            spawn_blocking(move || registry.refresh_or_warn()).await;
        }
        self.registry.get(id)
    }

    // -- When ----------------------------------------------------------------

    async fn run(self: Arc<Self>) {
        // Once the index is loaded. The catalog reports only that it was, so
        // if it couldn't be, ask it to try again.
        while tokio::time::timeout(self.timing.poll, self.catalog.changed())
            .await
            .is_err()
        {
            self.refresh().await;
        }
        self.follow().await;
        self.sweep();
        let mut poll = tokio::time::interval(self.timing.poll);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        poll.tick().await;
        let mut next_sweep = tokio::time::Instant::now() + with_jitter(self.timing.sweep);
        loop {
            tokio::select! {
                () = self.catalog.changed() => self.follow().await,
                () = self.check_soon.notified() => {
                    tokio::time::sleep(self.timing.debounce).await;
                    let ids = std::mem::take(&mut *self.to_check.lock().unwrap());
                    tokio::spawn(self.clone().check(ids, false));
                }
                _ = poll.tick() => self.poll().await,
                () = tokio::time::sleep_until(next_sweep) => {
                    self.sweep();
                    next_sweep = tokio::time::Instant::now() + with_jitter(self.timing.sweep);
                }
                () = self.woke.notified() => self.wake().await,
            }
        }
    }

    /// Notice when the machine was asleep. On its own, so that slow work in
    /// `run` doesn't look like sleep.
    async fn watch_clock(self: Arc<Self>) {
        let mut last = SystemTime::now();
        loop {
            // Timers stand still while the machine sleeps, but the wall clock
            // doesn't.
            tokio::time::sleep(CLOCK_INTERVAL).await;
            let now = SystemTime::now();
            if now.duration_since(last).unwrap_or_default() > CLOCK_INTERVAL * 3 {
                self.woke.notify_one();
            }
            last = now;
        }
    }

    /// Catch up after the machine was asleep.
    async fn wake(self: &Arc<Self>) {
        // The sockets are most likely dead, without this side knowing.
        for doc in self.followed.lock().unwrap().values_mut() {
            doc.listener = None;
            // Has `follow` open a new one.
            doc.stamp = None;
        }
        self.failures.lock().unwrap().clear();
        self.follow().await;
        self.sweep();
    }

    /// Ask about every document that can be synced.
    fn sweep(self: &Arc<Self>) {
        let ids = self.catalog.syncable().into_iter().map(|d| d.id).collect();
        tokio::spawn(self.clone().check(ids, true));
    }

    /// Have the catalog look at the index and all documents again.
    async fn refresh(&self) {
        let catalog = self.catalog.clone();
        if let Err(e) = spawn_blocking(move || catalog.refresh()).await {
            self.log_once("the index", &format!("{e:#}"));
        }
    }

    async fn poll(self: &Arc<Self>) {
        for doc in self.followed.lock().unwrap().values_mut() {
            if doc.is_unread {
                // Has `follow` look at it again.
                doc.stamp = None;
            }
        }
        // Finds documents that are gone, or back. Signals `follow`.
        self.refresh().await;
        let now = Instant::now();
        let mut ids: HashSet<String> = {
            let followed = self.followed.lock().unwrap();
            let is_silent = |d: &Followed| {
                let listener = d.listener.as_ref();
                listener.is_some_and(|l| !l.is_connected.load(Ordering::Relaxed))
            };
            let silent = followed.iter().filter(|(_, d)| is_silent(d));
            silent.map(|(id, _)| id.clone()).collect()
        };
        {
            let mut failures = self.failures.lock().unwrap();
            failures.retain(|id, _| self.catalog.syncable_one(id).is_some());
            for (id, failure) in failures.iter() {
                if failure.retry_at <= now {
                    ids.insert(id.clone());
                } else {
                    ids.remove(id);
                }
            }
        }
        tokio::spawn(self.clone().check(ids, false));
    }

    /// Ask the document's remote soon whether it needs a sync.
    fn request_check(&self, id: &str) {
        self.to_check.lock().unwrap().insert(id.to_string());
        self.check_soon.notify_one();
    }

    // -- Local changes -------------------------------------------------------

    /// Report changes in the stores that are watched here to the catalog.
    async fn watch_stores(self: Arc<Self>) {
        let mut events = self.registry.watcher().subscribe();
        while let Some(event) = events.recv().await {
            if event.need_rescan() {
                // Something may have been missed. Cheap: compares the files'
                // times, and reads only what changed.
                tokio::time::sleep(self.timing.debounce).await;
                while events.try_recv().is_ok() {}
                self.refresh().await;
                continue;
            }
            let followed = self.followed.lock().unwrap();
            let is_in = |dir: &Path, path: &Path| {
                let name = path.file_name().and_then(|n| n.to_str());
                path == dir || (path.parent() == Some(dir) && !name.is_some_and(is_store_noise))
            };
            for (id, doc) in followed.iter() {
                let Some(watch) = &doc.watch else { continue };
                if event.paths.iter().any(|p| is_in(watch.dir(), p)) {
                    self.registry.changes().add(id);
                }
            }
        }
    }

    /// Follow the documents that are Active now, and sync those whose files
    /// changed.
    async fn follow(self: &Arc<Self>) {
        let syncable = self.catalog.syncable();
        self.check_newly_allowed(&syncable);
        self.log_unknown_remotes();
        let mut active: HashMap<String, _> = HashMap::new();
        for doc in syncable {
            if doc.is_active {
                active.insert(doc.id.clone(), doc);
            }
        }
        let mut dropped = Vec::new();
        {
            let mut followed = self.followed.lock().unwrap();
            followed.retain(|id, doc| {
                let keep = active.get(id).is_some_and(|a| a.path == doc.path);
                if !keep {
                    dropped.extend(doc.watch.take());
                }
                keep
            });
            active.retain(|id, now| {
                followed.get(id).is_none_or(|doc| {
                    let is_replaced = doc.watch.as_ref().is_some_and(|w| !w.is_current());
                    now.stamp != doc.stamp || is_replaced
                })
            });
        }
        if active.is_empty() && dropped.is_empty() {
            return;
        }
        let this = self.clone();
        spawn_blocking(move || {
            // Changing what is watched can take a moment.
            drop(dropped);
            for (id, doc) in active {
                this.look_at(&id, &doc.path, doc.stamp);
            }
        })
        .await;
    }

    /// Ask about the documents that can be synced, or uploaded, since the last
    /// call. The first sweep has covered those that already could.
    fn check_newly_allowed(&self, syncable: &[crate::catalog::Syncable]) {
        let now = syncable.iter().map(|d| (d.id.clone(), d.may_upload));
        let Some(before) = self.seen.lock().unwrap().replace(now.collect()) else {
            return;
        };
        for doc in syncable {
            if before
                .get(&doc.id)
                .is_none_or(|could| doc.may_upload && !could)
            {
                self.request_check(&doc.id);
            }
        }
    }

    fn log_unknown_remotes(&self) {
        for doc in self.catalog.held() {
            if !doc.is_known_remote {
                let remote = redact_url_userinfo(&doc.remote_url);
                let message = format!(
                    "{}: not syncing with {remote}, which this machine hasn't used before, until \
                     `verso daemon allow`",
                    doc.path
                );
                self.log_once(&format!("remote {}", doc.path), &message);
            }
        }
    }

    /// Look for local changes in the Active document `id`, whose files are in
    /// the state `stamp`. Blocks.
    fn look_at(self: &Arc<Self>, id: &str, path: &str, stamp: Option<Stamp>) {
        // Without a store it is gone, which the next refresh notices.
        let Ok(store) = Store::open_for_file(Path::new(path)) else {
            return;
        };
        let watch = self.watch_store(id, &store);
        // After watching, so a change in between isn't missed.
        let local = read_local(&store);
        if let Err(e) = &local {
            if !is_held(e) {
                self.log_once(id, &format!("could not read {path}: {e:#}"));
            }
        }
        let is_new = {
            let mut followed = self.followed.lock().unwrap();
            let doc = followed.entry(id.to_string()).or_insert_with(|| Followed {
                path: path.to_string(),
                stamp: None,
                is_unread: true,
                watch: None,
                listener: None,
            });
            let is_new = doc.is_unread;
            doc.stamp = stamp;
            // Kept even if the document can't be read. On macOS, dropping it
            // and watching again would report a possible change, and so lead
            // straight back here.
            if let Some(watch) = watch {
                doc.watch = watch;
            }
            doc.is_unread = local.is_err();
            let Ok(local) = &local else { return };
            // No socket to a remote that has no document.
            let target = local.as_ref().map(|l| &l.target);
            if doc.listener.as_ref().map(|l| &l.target) != target {
                doc.listener = target.map(|t| self.listen(id, t.clone()));
            }
            is_new
        };
        let Ok(Some(local)) = local else { return };
        match self.syncer.last(id) {
            Some(last) if !last.is_outdated(&local) => {}
            // The same commits as at the last try, which will be repeated
            // when it is time.
            _ if self.has_failed_with(id, &local) => {}
            // Often in sync already, as most are when the daemon starts.
            None if is_new => self.request_check(id),
            _ => self.request_sync(id, None),
        }
    }

    /// A new watch on a document's store directory, or `Some(None)` if it
    /// can't be watched. `None` if there is a watch already.
    fn watch_store(&self, id: &str, store: &Store) -> Option<Option<DirWatch>> {
        let is_watched = {
            let followed = self.followed.lock().unwrap();
            let watch = followed.get(id).and_then(|d| d.watch.as_ref());
            watch.is_some_and(DirWatch::is_current)
        };
        if is_watched {
            return None;
        }
        let dir = store.verso_dir();
        match self.registry.watcher().watch(&dir) {
            Ok(watch) => Some(Some(watch)),
            Err(e) => {
                let dir = dir.display();
                self.log_once(&format!("watch {id}"), &format!("not watching {dir}: {e}"));
                Some(None)
            }
        }
    }

    // -- Remote changes ------------------------------------------------------

    fn listen(self: &Arc<Self>, id: &str, target: SyncTarget) -> Listener {
        let is_connected = Arc::new(AtomicBool::new(false));
        let (this, id) = (Arc::downgrade(self), id.to_string());
        let (connected, to) = (is_connected.clone(), target.clone());
        let (min, max) = self.timing.reconnect;
        let task = tokio::spawn(async move {
            let mut delay = min;
            loop {
                if let Ok(mut socket) = open_socket(&to).await {
                    connected.store(true, Ordering::Relaxed);
                    let opened = Instant::now();
                    // For what changed before it was open.
                    let mut is_news = true;
                    loop {
                        if is_news {
                            let Some(this) = this.upgrade() else { return };
                            this.request_check(&id);
                        }
                        let next = tokio::time::timeout(SOCKET_TIMEOUT, socket.next());
                        is_news = match next.await {
                            Ok(Some(Ok(message))) => message.is_text(),
                            _ => break,
                        };
                    }
                    connected.store(false, Ordering::Relaxed);
                    if opened.elapsed() > SOCKET_TIMEOUT {
                        delay = min;
                    }
                }
                // `poll` asks meanwhile.
                tokio::time::sleep(with_jitter(delay)).await;
                delay = (delay * 2).min(max);
            }
        });
        Listener {
            target,
            is_connected,
            task,
        }
    }

    /// Ask the remotes of the documents `ids`, and sync those that differ. A
    /// sweep also tries again to sync the ones that were held back.
    async fn check(self: Arc<Self>, ids: HashSet<String>, is_sweep: bool) {
        if ids.is_empty() {
            return;
        }
        let since = Instant::now();
        let this = self.clone();
        let docs = spawn_blocking(move || this.local_states(ids)).await;
        let mut by_server: HashMap<String, Vec<(String, LocalState)>> = HashMap::new();
        for (id, local) in docs {
            let server = local.target.url.trim_end_matches('/').to_string();
            by_server.entry(server).or_default().push((id, local));
        }
        for (server, docs) in by_server {
            let this = self.clone();
            tokio::spawn(async move {
                for batch in docs.chunks(MAX_BATCH) {
                    this.check_batch(&server, batch, since, is_sweep).await;
                }
            });
        }
    }

    /// Read the documents `ids`, leaving out those that can't be synced.
    fn local_states(self: &Arc<Self>, ids: HashSet<String>) -> Vec<(String, LocalState)> {
        let mut found = Vec::new();
        for id in ids {
            let Some(doc) = self.catalog.syncable_one(&id) else {
                continue;
            };
            let read =
                Store::open_for_file(Path::new(&doc.path)).and_then(|store| read_local(&store));
            match read {
                Ok(Some(local)) => found.push((id, local)),
                Ok(None) => {}
                Err(e) => {
                    if !is_held(&e) {
                        self.log_once(&id, &format!("could not read {}: {e:#}", doc.path));
                    }
                    self.note_failure(&id, None, None);
                }
            }
        }
        found
    }

    /// Ask `server` about `docs`, and act on what it says. Returns a task that goes
    /// on with those it left out: they are asked about one by one, which can take
    /// long and must not hold up the others.
    async fn check_batch(
        self: &Arc<Self>,
        server: &str,
        docs: &[(String, LocalState)],
        since: Instant,
        is_sweep: bool,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let doc_ids: HashSet<&str> = docs.iter().map(|(_, l)| l.target.doc_id.as_str()).collect();
        let states = match fetch_states(server, &doc_ids).await {
            Ok(states) => {
                self.logged.lock().unwrap().remove(server);
                states
            }
            Err(e) => {
                let error = describe(&e);
                let name = redact_url_userinfo(server);
                // Only the first, as the text can differ each time.
                if !self.logged.lock().unwrap().contains_key(server) {
                    self.log_once(server, &format!("could not check {name}: {error}"));
                }
                for (id, local) in docs {
                    let is_followed = self.followed.lock().unwrap().contains_key(id);
                    if is_unsupported(&e) {
                        // An older server. A sync asks it for everything, so
                        // the documents that are swept are left alone.
                        if is_followed && !self.is_waiting(id, local, None) {
                            self.request_sync(id, None);
                        }
                        continue;
                    }
                    self.catalog
                        .remote_checked(id, since, &local.target, Err(error.clone()));
                    if let Some(doc) = self.registry.get(id) {
                        doc.note_sync_failure(false).await;
                    }
                    // A retry of a Cold document must wait again too, not
                    // come with every poll.
                    if is_followed || self.failures.lock().unwrap().contains_key(id) {
                        self.note_failure(id, None, None);
                    }
                }
                return None;
            }
        };
        let mut missing = Vec::new();
        for (id, local) in docs {
            let Some(remote) = states.get(&local.target.doc_id) else {
                missing.push((id.clone(), local.clone()));
                continue;
            };
            let last = self.syncer.last(id);
            let is_held_back = last.as_ref().is_some_and(LastSync::is_held_back);
            if needs_sync(local, remote, last.as_ref()) || (is_sweep && is_held_back) {
                // A sweep, or a socket that opened again, is no reason to try
                // sooner.
                if self.is_waiting(id, local, Some(remote)) {
                    continue;
                }
                self.request_sync(id, Some(remote.clone()));
            } else {
                let matched = remote.matches(local).then(|| Matched::of(local));
                if !self.note_checked(id, local, since, Ok(matched)) {
                    continue;
                }
                let doc = self.registry.get(id);
                if !remote.matches(local) {
                    if let (Some(doc), Some(last)) = (doc, last) {
                        doc.note_sync(&last).await;
                    }
                    continue;
                }
                if let Some(doc) = doc {
                    doc.note_in_sync(remote.head.clone()).await;
                }
            }
        }
        if missing.is_empty() {
            return None;
        }
        let (this, server) = (self.clone(), server.to_string());
        let settled = async move { this.settle_missing(&server, &missing, since).await };
        Some(tokio::spawn(settled))
    }

    /// Note why `server` left the documents `docs` out of its answer.
    async fn settle_missing(&self, server: &str, docs: &[(String, LocalState)], since: Instant) {
        let ids: HashSet<&str> = docs.iter().map(|(_, l)| l.target.doc_id.as_str()).collect();
        let deleted = self.ask_if_deleted(server, ids.into_iter()).await;
        for (id, local) in docs {
            let error = match deleted.contains(&local.target.doc_id) {
                true => cli::DocumentDeleted.to_string(),
                false => "the server doesn't have this document".to_string(),
            };
            self.log_once(id, &format!("{}: {error}", self.name(id)));
            self.note_checked(id, local, since, Err(error));
        }
    }

    /// Which of the documents `ids` were deleted, going by what `server` says.
    /// Asking also records that.
    async fn ask_if_deleted(
        &self,
        server: &str,
        ids: impl Iterator<Item = &str>,
    ) -> HashSet<String> {
        let mut queries = Vec::new();
        {
            let mut asked = self.asked_if_deleted.lock().unwrap();
            asked.retain(|_, at| at.elapsed() < self.timing.sweep / 2);
            for id in ids {
                let key = (server.to_string(), id.to_string());
                if asked.contains_key(&key) {
                    continue;
                }
                asked.insert(key.clone(), Instant::now());
                queries.push(async move {
                    let (server, id) = key;
                    let _permit = self.queries.acquire().await;
                    let head = in_time(cli::query_server_head(&server, &id)).await;
                    let is_deleted = head.is_err_and(|e| e.is::<cli::DocumentDeleted>());
                    is_deleted.then_some(id)
                });
            }
        }
        let answers = futures_util::stream::iter(queries).buffer_unordered(MAX_QUERIES);
        answers.filter_map(std::future::ready).collect().await
    }

    // -- Syncing -------------------------------------------------------------

    /// Sync the document `id` in the background, or once more if that is
    /// already happening. `remote` is what called for it, if anything.
    fn request_sync(self: &Arc<Self>, id: &str, remote: Option<RemoteState>) {
        {
            let mut jobs = self.jobs.lock().unwrap();
            if let Some(changed) = jobs.get_mut(id) {
                *changed = true;
                return;
            }
            jobs.insert(id.to_string(), false);
        }
        let (this, id) = (self.clone(), id.to_string());
        tokio::spawn(async move {
            let _permit = this.permits.acquire().await;
            let (job, job_id) = (this.clone(), id.clone());
            // On its own, so that a panic can't leave the job listed.
            let job = tokio::spawn(async move { job.sync_in_background(&job_id, remote).await });
            if let Err(e) = job.await {
                eprintln!("warning: a sync stopped: {e}");
                this.catalog.sync_failed(&id, "the sync stopped".into());
            }
            if this.jobs.lock().unwrap().remove(&id) == Some(true) {
                // Asking first, as the sync may have dealt with it.
                this.request_check(&id);
            }
        });
    }

    async fn sync_in_background(self: &Arc<Self>, id: &str, remote: Option<RemoteState>) {
        let Some(known) = self.catalog.syncable_one(id) else {
            return;
        };
        let doc = self.doc(id).await;
        let Some(doc) = doc.filter(|_| Path::new(&known.path).exists()) else {
            // Gone since the last refresh. Marks it as missing.
            self.refresh().await;
            return;
        };
        let store = doc.store().clone();
        let local = spawn_blocking(move || read_local(&store)).await;
        match self.sync(id, &doc, remote.clone(), true).await {
            Ok(_) => {}
            // Nothing is known yet about the files it has now.
            Err(_) if self.was_relocated(id, &doc).await => {
                self.refresh().await;
                self.request_check(id);
            }
            Err(e) => {
                self.log_once(id, &format!("{}: {}", known.path, describe(&e)));
                self.note_failure(id, local.ok().flatten(), remote);
            }
        }
    }

    /// Sync the document `id`, and tell the catalog and open pages.
    async fn sync(
        self: &Arc<Self>,
        id: &str,
        doc: &DocRuntime,
        remote: Option<RemoteState>,
        is_background: bool,
    ) -> Result<LastSync> {
        let _turn = self.syncer.turn(id).await;
        // As it is now: the catalog may not know yet. A config that can't be
        // read makes the sync fail, below.
        let store = doc.store().clone();
        let (is_excluded, is_archived) = spawn_blocking(move || -> Result<_> {
            let config = crate::catalog::read_config_now(&store);
            let is_excluded = index::is_excluded(&store, config.as_ref())?;
            Ok((is_excluded, index::is_archived(&store)?))
        })
        .await?;
        anyhow::ensure!(
            !is_archived,
            "the document is archived, so it isn't synced\n  hint: unarchive it on verso's home \
             page first (run `verso open` without a file)"
        );
        anyhow::ensure!(
            !is_excluded,
            "the document is excluded from syncing\n  hint: run `verso daemon include` on it first"
        );
        self.catalog.sync_started(id);
        let on_applied = |report: &crate::sync::SyncReport| {
            if let Some(summary) = doc.announce_sync(report) {
                eprintln!("sync: {}: {summary}", self.name(id));
                let file = doc.store().working_copy_path();
                eprint!("{}", describe_discarded(&report.discarded, &file));
            }
        };
        let request = SyncRequest {
            write_lock: Some(doc.write_lock()),
            on_applied: Some(&on_applied),
            is_background,
            remote,
        };
        let result = self.syncer.sync(id, doc.store(), request).await;
        let (catalog, key) = (self.catalog.clone(), id.to_string());
        match &result {
            Ok(last) => {
                self.failures.lock().unwrap().remove(id);
                self.logged.lock().unwrap().remove(id);
                doc.note_sync(last).await;
                if last.report.held {
                    let name = self.name(id);
                    let message = format!(
                        "{name}: has changes that stay on this machine until `verso daemon allow`"
                    );
                    self.log_once(&format!("upload {id}"), &message);
                }
                if last.report.pushed {
                    eprintln!("sync: {}: pushed", self.name(id));
                }
                if let Some(message) = &last.report.message {
                    let name = self.name(id);
                    self.log_once(&format!("held {id}"), &format!("{name}: {message}"));
                } else {
                    self.logged.lock().unwrap().remove(&format!("held {id}"));
                }
                let report = &last.report;
                let state = report.state;
                let matches = state == SyncState::Synced && !report.held && !report.unpushed;
                let matched = matches.then(|| Matched::of(last.local()));
                let message = report.message.clone();
                spawn_blocking(move || catalog.synced(&key, state, message, matched)).await;
            }
            Err(_) if self.was_relocated(id, doc).await => {
                spawn_blocking(move || catalog.sync_dropped(&key)).await;
            }
            Err(e) => {
                let error = describe(e);
                doc.note_sync_failure(crate::sync::is_push_failure(e)).await;
                spawn_blocking(move || catalog.sync_failed(&key, error)).await;
            }
        }
        result
    }

    async fn was_relocated(&self, id: &str, doc: &DocRuntime) -> bool {
        let (id, store) = (id.to_string(), doc.store().clone());
        spawn_blocking(move || crate::sync::was_relocated(&id, &store)).await
    }

    // -- Failures ------------------------------------------------------------

    /// Tell the catalog what a check of `id` that began at `since` found, and
    /// drop the retry of an earlier failure. Returns false, and does neither,
    /// if the answer is too old: when a sync has failed since, its error still
    /// shows, and the retry asks again.
    fn note_checked(
        &self,
        id: &str,
        local: &LocalState,
        since: Instant,
        found: Result<Option<Matched>, String>,
    ) -> bool {
        // Held for both, or a sync that fails in between would lose its retry.
        let mut failures = self.failures.lock().unwrap();
        let is_used = self.catalog.remote_checked(id, since, &local.target, found);
        if is_used {
            failures.remove(id);
        }
        is_used
    }

    /// Have `poll` try the document `id` again. A sync that failed, of
    /// `local`, waits longer each time.
    /// `remote` is what the remote had, if known.
    fn note_failure(&self, id: &str, local: Option<LocalState>, remote: Option<RemoteState>) {
        let mut failures = self.failures.lock().unwrap();
        let count = failures.get(id).map_or(0, |f| f.count);
        let count = count + u32::from(local.is_some());
        // By the next poll at first, then every second one, and so on.
        let wait = match count {
            0 => Duration::ZERO,
            n => self.timing.poll * 2u32.pow(n.min(16)) / 4,
        };
        let old = failures.remove(id).map(|f| (f.local, f.remote));
        let (local, remote) = match local {
            Some(local) => (Some(local), remote),
            None => old.unwrap_or_default(),
        };
        let failure = Failure {
            count,
            retry_at: Instant::now() + wait.min(MAX_BACKOFF.max(self.timing.poll)),
            local,
            remote,
        };
        failures.insert(id.to_string(), failure);
    }

    /// Whether the document `id` failed to sync, has to wait before the next
    /// try, and nothing has changed since on either side. An unknown `remote`
    /// counts as unchanged.
    fn is_waiting(&self, id: &str, local: &LocalState, remote: Option<&RemoteState>) -> bool {
        let failures = self.failures.lock().unwrap();
        failures.get(id).is_some_and(|f| {
            f.retry_at > Instant::now()
                && f.local.as_ref().is_some_and(|l| l.has_same_commits(local))
                && (remote.is_none() || f.remote.as_ref() == remote)
        })
    }

    fn has_failed_with(&self, id: &str, local: &LocalState) -> bool {
        let failures = self.failures.lock().unwrap();
        let tried = failures.get(id).and_then(|f| f.local.as_ref());
        tried.is_some_and(|tried| tried.has_same_commits(local))
    }

    fn name(&self, id: &str) -> String {
        let path = self.catalog.syncable_one(id).map(|d| d.path);
        path.unwrap_or_else(|| id.to_string())
    }

    /// Log a problem with `subject`, unless it is the same as the last one.
    fn log_once(&self, subject: &str, problem: &str) {
        let mut logged = self.logged.lock().unwrap();
        if logged.get(subject).map(String::as_str) != Some(problem) {
            eprintln!("sync: {problem}");
            logged.insert(subject.to_string(), problem.to_string());
        }
    }
}

/// [`LocalState::read_briefly`], with a panic as an error: one bad document
/// must not end the sync of all others. `None` also for a remote that may not
/// be contacted.
fn read_local(store: &Store) -> Result<Option<LocalState>> {
    let read = std::panic::AssertUnwindSafe(|| LocalState::read_briefly(store));
    let local =
        std::panic::catch_unwind(read).unwrap_or_else(|_| anyhow::bail!("reading it panicked"))?;
    Ok(local.filter(|l| l.consent.may_contact()))
}

/// `error` in one line, fit to log and show: it can hold whatever the server
/// answered, such as a whole error page. How to get back text that the sync
/// discarded is never cut.
fn describe(error: &anyhow::Error) -> String {
    let one_line = |text: &str, max: usize| -> String {
        let text = redact_url_userinfo(text);
        let is_long = text.chars().nth(max).is_some();
        let line = text.chars().take(max);
        let line = line.map(|c| if c.is_control() { ' ' } else { c });
        line.chain(is_long.then_some('…')).collect()
    };
    match error.downcast_ref::<crate::sync::FailedAfterMerge>() {
        Some(e) => {
            let error = one_line(&e.error, MAX_ERROR);
            format!("{error} {}", one_line(&e.details, usize::MAX))
        }
        None => one_line(&format!("{error:#}"), MAX_ERROR),
    }
}

// ---------------------------------------------------------------------------
// Talking to remotes
// ---------------------------------------------------------------------------

/// The state of each of `doc_ids` that the server has.
pub(crate) async fn fetch_states(
    server: &str,
    doc_ids: &HashSet<&str>,
) -> Result<HashMap<String, RemoteState>> {
    let url = format!("{server}/graphql");
    let variables = serde_json::json!({ "ids": doc_ids });
    let answer = cli::graphql_post(&url, remote_api::GET_SYNC_STATES, variables);
    let data = in_time(answer).await?;
    let states = data["documentSyncStates"]
        .as_array()
        .context("no documentSyncStates in response")?;
    let text = |value: &serde_json::Value| value.as_str().map(str::to_string);
    let parse = |state: &serde_json::Value| {
        let remote = RemoteState {
            head: text(&state["head"]).filter(|h| !h.is_empty()),
            comments_digest: text(&state["commentsDigest"])?,
        };
        Some((text(&state["docId"])?, remote))
    };
    Ok(states.iter().filter_map(parse).collect())
}

/// Whether `error` is from a server that doesn't have the query: it names the
/// field it doesn't know, or ignores it.
fn is_unsupported(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("documentSyncStates")
}

async fn in_time<T>(answer: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(ANSWER_TIMEOUT, answer)
        .await
        .context("the server took too long to answer")?
}

/// Open a WebSocket for changes to the document `target` names. The messages
/// only matter as signals.
async fn open_socket(
    target: &SyncTarget,
) -> Result<impl Stream<Item = tungstenite::Result<tungstenite::Message>> + Unpin> {
    let server = target.url.trim_end_matches('/');
    let doc_id =
        percent_encoding::utf8_percent_encode(&target.doc_id, percent_encoding::NON_ALPHANUMERIC);
    let key = handshake::client::generate_key();
    let request = cli::socket_client()?
        .get(format!("{server}/d/{doc_id}/api/ws"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", &key);
    let response = in_time(async { Ok(request.send().await?) }).await?;
    let accept = response.headers().get("Sec-WebSocket-Accept");
    let expected = handshake::derive_accept_key(key.as_bytes());
    anyhow::ensure!(
        response.status() == reqwest::StatusCode::SWITCHING_PROTOCOLS
            && accept.is_some_and(|a| a.as_bytes() == expected.as_bytes()),
        "the server didn't open a WebSocket ({})",
        response.status()
    );
    let stream = in_time(async { Ok(response.upgrade().await?) }).await?;
    Ok(WebSocketStream::from_raw_socket(stream, Role::Client, None).await)
}

/// `duration` and up to a quarter more, so that many daemons, or documents,
/// don't ask at the same moment.
fn with_jitter(duration: Duration) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let random = std::collections::hash_map::RandomState::new().build_hasher();
    duration + duration.mul_f64((random.finish() % 1000) as f64 / 4000.0)
}

#[cfg(test)]
mod tests;
