//! The document API (`spec/api/`) over the documents of a [`DocRegistry`]: the backend for
//! `verso-api`, and `/graphql` of `verso serve`. The daemon's `/graphql` is in
//! [`crate::graphql`], and uses the same backend. The REST routes that read a document
//! use the functions here too.

use super::*;
use crate::consent;
use crate::sync::SyncTarget;
use async_graphql::{EmptyMutation, EmptySubscription, Schema};
use async_trait::async_trait;
use futures_util::{stream, StreamExt};
use verso_api::{
    ApiError, Backend, Capabilities, DocumentBackend, DocumentState, ErrorCode, Revisions,
    Selection, SyncStatusState, Walk,
};
use verso_core::store::is_valid_object_name;

type ServeSchema = Schema<verso_api::Query, EmptyMutation, EmptySubscription>;

fn schema(registry: Arc<DocRegistry>) -> ServeSchema {
    Schema::build(
        verso_api::Query::default(),
        EmptyMutation,
        EmptySubscription,
    )
    .data(backend(registry))
    .extension(verso_api::ReadOnce)
    .finish()
}

/// The schema as text, to compare it with the document API in `spec/api/`.
#[cfg(test)]
pub(crate) fn sdl() -> String {
    Schema::build(
        verso_api::Query::default(),
        EmptyMutation,
        EmptySubscription,
    )
    .finish()
    .sdl()
}

/// `/graphql` of `verso serve`, with no access checks: serve it through
/// [`guard::protect`]. Only by `POST`, so that a link can't send a request.
pub(super) fn router(registry: Arc<DocRegistry>) -> Router {
    Router::new()
        .route("/graphql", post(execute))
        .with_state(schema(registry))
}

/// [`Json`] refuses a body that isn't declared to be JSON, which another site's page
/// could send without asking this server first.
async fn execute(
    State(schema): State<ServeSchema>,
    Json(request): Json<async_graphql::Request>,
) -> Json<async_graphql::Response> {
    Json(schema.execute(request).await)
}

/// The backend for the documents in `registry`.
pub(crate) fn backend(registry: Arc<DocRegistry>) -> Backend {
    Arc::new(WorkingCopies {
        registry,
        logged: Mutex::default(),
    })
}

/// How many documents of a list are read at the same time.
const READS_AT_ONCE: usize = 8;

/// How many messages [`WorkingCopies`] remembers.
const MAX_LOGGED: usize = 1000;

struct WorkingCopies {
    registry: Arc<DocRegistry>,
    /// What was logged already: a page asks for a damaged record again and again.
    logged: Mutex<HashSet<String>>,
}

#[async_trait]
impl DocumentBackend for WorkingCopies {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            sync: false,
            workspace: self.registry.scope != ServeScope::Single,
            // This also stands for `pushToRemote`, which isn't there yet. Once it is, this
            // can be true: `share` and `sync_status` are read already.
            remotes: false,
            assets_by_revision: true,
        }
    }

    async fn document(&self, id: &str, want: Selection) -> Result<Option<DocumentState>, ApiError> {
        match self.registry.lookup(id).await {
            Some(doc) => load(doc, want).await.map(Some),
            None => Ok(None),
        }
    }

    async fn default_document(&self, want: Selection) -> Result<Option<DocumentState>, ApiError> {
        match self.registry.doc_at_root() {
            Some(doc) => load(doc.clone(), want).await.map(Some),
            None => Ok(None),
        }
    }

    async fn documents(&self, want: Selection) -> Result<Vec<DocumentState>, ApiError> {
        let registry = self.registry.clone();
        let listed = spawn_blocking(move || registry.workspace_docs()).await;
        // Together, as finding the author can run `git` for each.
        let reads = listed.map_err(to_api_error)?.into_iter().map(|doc| async {
            let name = doc.path.clone();
            let state = load(doc, want).await;
            state.map_err(|e| self.log(&format!("{name}.md is left out of the list: {e}")))
        });
        let states = stream::iter(reads.collect::<Vec<_>>()).buffered(READS_AT_ONCE);
        Ok(states
            .filter_map(|state| async { state.ok() })
            .collect()
            .await)
    }

    fn log(&self, message: &str) {
        let mut logged = self.logged.lock().unwrap();
        if logged.contains(message) {
            return;
        }
        if logged.len() >= MAX_LOGGED {
            logged.clear();
        }
        logged.insert(message.to_string());
        eprintln!("warning: {}", crate::terminal::printable(message));
    }
}

fn to_api_error(error: anyhow::Error) -> ApiError {
    let message = format!("{error:#}");
    match crate::catalog::is_held(&error) {
        true => ApiError::new(ErrorCode::Busy, message),
        false => ApiError::internal(message),
    }
}

async fn load(doc: Arc<DocRuntime>, want: Selection) -> Result<DocumentState, ApiError> {
    let reading = doc.clone();
    let mut state = spawn_blocking(move || read_document(&reading, want))
        .await
        .map_err(to_api_error)?;
    if want.sync_status {
        state.sync_status = Some(Ok(sync_status(&doc, Ok(state.head.clone())).await));
    }
    Ok(state)
}

/// Read what `want` asks for, except `sync_status`, all under one lock.
pub(super) fn read_document(doc: &DocRuntime, want: Selection) -> Result<DocumentState> {
    let store = &doc.store;
    // Before taking the lock, as this can run `git`.
    let writes_as = want.writes_as.then(|| {
        let author = find_author(store).map_err(to_api_error)?;
        Ok(author.map(|(name, email, _)| {
            let person = verso_core::identity::contributor_for(name, email, None);
            verso_api::WriteIdentity {
                contributor_id: person.id.into(),
                name: person.name,
                email: person.email,
            }
        }))
    });
    let _guard = store.read_lock()?;
    let content = match want.content || want.title {
        true => Some(store.read_working_copy()?),
        false => None,
    };
    Ok(DocumentState {
        id: doc.local_id.clone(),
        head: store.read_head()?,
        filename: filename(store),
        path: Some(doc.path.clone()),
        read_only: false,
        title: content.as_deref().map(|content| title(store, content)),
        content: content.filter(|_| want.content),
        writes_as,
        contributors: want
            .contributors
            .then(|| read_contributors(store).map_err(to_api_error)),
        annotations: want
            .annotations
            .then(|| store.read_comments().map_err(to_api_error)),
        share: want.share.then(|| share_info(store).map_err(to_api_error)),
        sync_status: None,
        revisions: Arc::new(StoreRevisions(store.clone())),
    })
}

/// [`Store::read_contributors`], but with the records as they are stored. It fails if one
/// of them is incomplete.
fn read_contributors(store: &Store) -> Result<Vec<serde_json::Value>> {
    let path = store.verso_dir().join("contributors.jsonl");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).context("failed to read contributors.jsonl"),
    };
    let mut records: Vec<serde_json::Value> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let record: serde_json::Value =
            serde_json::from_str(line).context("invalid JSON in contributors.jsonl")?;
        let id = record.get("id").and_then(|id| id.as_str());
        match id.map(|id| (id.to_string(), by_id.get(id))) {
            Some((_, Some(&index))) => {
                records[index] = objects::merge_contributor_json(record, &records[index]);
            }
            Some((id, None)) => {
                by_id.insert(id, records.len());
                records.push(record);
            }
            None => records.push(record),
        }
    }
    Ok(records)
}

pub(super) fn filename(store: &Store) -> String {
    format!("{}.md", store.stem)
}

/// The title of `store`'s document, if it has the text `content`.
pub(super) fn title(store: &Store, content: &str) -> String {
    verso_api::title_of(content).unwrap_or_else(|| filename(store))
}

struct StoreRevisions(Arc<Store>);

impl StoreRevisions {
    async fn read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Store) -> Result<T, ApiError> + Send + 'static,
    ) -> Result<T, ApiError> {
        let store = self.0.clone();
        spawn_blocking(move || {
            let _guard = store.read_lock().map_err(to_api_error)?;
            read(&store)
        })
        .await
    }
}

#[async_trait]
impl Revisions for StoreRevisions {
    async fn walk(&self, walk: &Walk) -> Result<Vec<Revision>, ApiError> {
        let walk = walk.clone();
        self.read(move |store| walk_revisions(store, &walk)).await
    }

    async fn find(&self, prefix: &str) -> Result<Vec<Revision>, ApiError> {
        let prefix = prefix.to_string();
        self.read(move |store| {
            let found = find_revisions(store, &prefix).map_err(to_api_error)?;
            found
                .into_iter()
                .collect::<Result<_>>()
                .map_err(to_api_error)
        })
        .await
    }

    async fn contents(&self, revisions: &[Revision]) -> Result<Vec<String>, ApiError> {
        let revisions = revisions.to_vec();
        self.read(move |store| {
            let contents = revisions.iter().map(|r| revision_content(store, r));
            contents.collect::<Result<_>>().map_err(to_api_error)
        })
        .await
    }
}

/// The revisions that `walk` finds in `store`.
pub(super) fn walk_revisions(store: &Store, walk: &Walk) -> Result<Vec<Revision>, ApiError> {
    walk.run(|id| read_revision(store, id).map_err(to_api_error))
}

/// The revision `id`. `None` if there is no such object, or if it is a text: objects/ also
/// has the texts of revisions, under names of the same form. An error if it can't be read
/// or is damaged.
fn read_revision(store: &Store, id: &str) -> Result<Option<Revision>> {
    // It can come from `HEAD` or a revision's file, and names a file here.
    if !is_valid_object_name(id) {
        return Ok(None);
    }
    let error = match store.read_revision(id) {
        Ok(revision) => return Ok(Some(revision)),
        Err(error) => error,
    };
    let is_missing = error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    // A text is stored under its hash, and a revision isn't.
    let is_text = || {
        let text = store.read_object(id).ok().map(String::from_utf8);
        text.is_some_and(|text| text.is_ok_and(|text| canon::content_hash(&text) == id))
    };
    match is_missing || is_text() {
        true => Ok(None),
        false => Err(error),
    }
}

/// The revisions in `store` whose IDs start with `prefix`, which must be lowercase hex. An
/// error among them is one that can't be read.
pub(super) fn find_revisions(store: &Store, prefix: &str) -> Result<Vec<Result<Revision>>> {
    if is_valid_object_name(prefix) {
        return Ok(read_revision(store, prefix)
            .transpose()
            .into_iter()
            .collect());
    }
    let mut found = Vec::new();
    let entries = match std::fs::read_dir(store.verso_dir().join("objects")) {
        Ok(entries) => entries,
        // Git doesn't keep an empty directory.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(e) => return Err(e).context("failed to list the revisions"),
    };
    for entry in entries {
        let name = entry.context("failed to list the revisions")?.file_name();
        // Others are temporary files.
        let name = name.to_str().filter(|name| is_valid_object_name(name));
        if let Some(name) = name.filter(|name| name.starts_with(prefix)) {
            found.extend(read_revision(store, name).transpose());
        }
    }
    Ok(found)
}

pub(super) fn revision_content(store: &Store, revision: &Revision) -> Result<String> {
    let hash = &revision.content_hash;
    // It comes from the revision's file, and names a file here.
    if !is_valid_object_name(hash) {
        anyhow::bail!("revision {} has an invalid content hash", revision.rev_id);
    }
    let bytes = store.read_object(hash)?;
    String::from_utf8(bytes).context("content is not valid UTF-8")
}

/// Whether `store` has a remote, and else how to share it.
pub(super) fn share_info(store: &Store) -> Result<verso_api::ShareInfo> {
    let shared = has_remote(store)?;
    Ok(verso_api::ShareInfo {
        shared,
        command: (!shared).then(|| share_command(store)),
    })
}

/// Where `doc` stands with its remote if its `HEAD` is `local_head`. An error from reading
/// that is reported as the state of the sync, rather than as a document without a head.
pub(super) async fn sync_status(
    doc: &DocRuntime,
    local_head: Result<Option<String>>,
) -> verso_api::SyncStatus {
    let mut snapshot = doc.sync.read().await.clone();
    if doc.changes.is_some() {
        // In the daemon, whether it syncs can change at any time.
        let is_synced = doc.is_background_synced.load(Ordering::Relaxed);
        if !is_synced {
            snapshot = match run_blocking_store(|| is_deleted(&doc.store)) {
                true => SyncStatus::Stopped {
                    reason: DELETED_REASON.to_string(),
                },
                false => SyncStatus::Disabled { reason: None },
            };
        } else if matches!(snapshot, SyncStatus::Disabled { .. }) {
            snapshot = SyncStatus::Idle {
                interval_millis: 0,
                last_sync_at: None,
                last_event: None,
            };
        }
    }
    let remote_head = doc.remote_head.lock().await.clone();

    let (state, last_synced_at, error) = match snapshot {
        SyncStatus::Disabled { .. } => (SyncStatusState::Disabled, None, None),
        SyncStatus::Stopped { reason } => (SyncStatusState::Disabled, None, Some(reason)),
        SyncStatus::Idle { last_sync_at, .. } | SyncStatus::Synced { last_sync_at, .. } => {
            let compared = match &local_head {
                Ok(local) => run_blocking_store(|| {
                    compare_heads(&doc.store, local.as_deref(), remote_head.as_deref())
                })
                .map_err(|e| format!("{e:#}")),
                // A corrupted or unreadable HEAD trumps any ahead/behind signal, so
                // that callers don't act on a stale-looking "synced".
                Err(e) => Err(format!("failed to read local HEAD: {e:#}")),
            };
            match compared {
                Ok(state) => (state, last_sync_at, None),
                Err(problem) => (SyncStatusState::Error, last_sync_at, Some(problem)),
            }
        }
        SyncStatus::Error {
            last_sync_at,
            message,
            ..
        } => (SyncStatusState::Error, last_sync_at, Some(message)),
        // Behind even if there are local commits to push too: they wait for the
        // remote's revisions. `error` says what to do about it.
        SyncStatus::RemoteAhead {
            last_sync_at,
            message,
            ..
        } => (SyncStatusState::Behind, last_sync_at, Some(message)),
        SyncStatus::Conflict {
            last_sync_at,
            message,
            ..
        } => (SyncStatusState::Conflict, last_sync_at, Some(message)),
    };
    verso_api::SyncStatus {
        enabled: state != SyncStatusState::Disabled,
        state,
        local_head: local_head.unwrap_or_default(),
        remote_head,
        last_synced_at,
        error,
    }
}

/// Whether the server said that the document was deleted from it. False if that
/// can't be read, as it only explains why there is no sync.
fn is_deleted(store: &Store) -> bool {
    let target = store.read_config().ok().as_ref().and_then(SyncTarget::of);
    target.is_some_and(|t| consent::of(&t.url, &t.doc_id).is_ok_and(|c| c.is_deleted))
}

/// The state of a sync that went well, going by the two heads: there can be commits to
/// push, or revisions to bring in, since then.
fn compare_heads(
    store: &Store,
    local: Option<&str>,
    remote: Option<&str>,
) -> Result<SyncStatusState> {
    let is_ancestor = |ancestor: &str, rev: &str| {
        crate::cli::is_ancestor(store, ancestor, rev).context("ancestor check failed")
    };
    Ok(match (local, remote) {
        // No remote head observed yet (sync just started / no pulls yet): don't
        // invent ahead/behind.
        (_, None) => SyncStatusState::Synced,
        // Fresh local document (no commits) but remote has a head: local is
        // strictly behind until a pull brings it up to date.
        (None, Some(_)) => SyncStatusState::Behind,
        (Some(local), Some(remote)) if local == remote => SyncStatusState::Synced,
        (Some(local), Some(remote)) => {
            if !is_ancestor(remote, local)? && is_ancestor(local, remote)? {
                SyncStatusState::Behind
            } else {
                // Also if they diverged: local has unpushed work, and the next
                // pull will merge or conflict.
                SyncStatusState::Ahead
            }
        }
    })
}

#[cfg(test)]
mod tests;
