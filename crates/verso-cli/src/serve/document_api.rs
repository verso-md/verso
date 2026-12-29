//! The document API (`spec/api/`) over the documents of a [`DocRegistry`]: the backend for
//! `verso-api`, and `/graphql` of `verso serve`. The daemon's `/graphql` is in
//! [`crate::graphql`], and uses the same backend. The REST routes that read a document
//! use the functions here too.

use super::*;
use async_graphql::{EmptyMutation, EmptySubscription, Schema};
use async_trait::async_trait;
use verso_api::{
    ApiError, Backend, Capabilities, DocumentBackend, DocumentState, ErrorCode, Revisions,
    Selection, SyncStatusState, Walk,
};

type ServeSchema = Schema<verso_api::Query, EmptyMutation, EmptySubscription>;

fn schema(registry: Arc<DocRegistry>) -> ServeSchema {
    Schema::build(
        verso_api::Query::default(),
        EmptyMutation,
        EmptySubscription,
    )
    .data(backend(registry))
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
        let mut states = Vec::new();
        for doc in listed.map_err(to_api_error)? {
            let name = doc.path.clone();
            match load(doc, want).await {
                Ok(state) => states.push(state),
                Err(e) => self.log(&format!("{name}.md is left out of the list: {e}")),
            }
        }
        Ok(states)
    }

    fn log(&self, message: &str) {
        if self.logged.lock().unwrap().insert(message.to_string()) {
            eprintln!("warning: {}", crate::terminal::printable(message));
        }
    }
}

fn to_api_error(error: anyhow::Error) -> ApiError {
    let message = error.to_string();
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
            .then(|| store.read_contributors().map_err(to_api_error)),
        annotations: want
            .annotations
            .then(|| store.read_comments().map_err(to_api_error)),
        share: want.share.then(|| share_info(store).map_err(to_api_error)),
        sync_status: None,
        revisions: Arc::new(StoreRevisions(store.clone())),
    })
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
        self.read(move |store| Ok(find_revisions(store, &prefix)))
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
    walk.run(|id| match store.read_revision(id) {
        Ok(revision) => Ok(Some(revision)),
        // objects/ also has the texts of revisions, under names of the same form.
        Err(_) if !is_revision_object(store, id) => Ok(None),
        Err(e) => Err(to_api_error(e)),
    })
}

/// Whether there is an object `id` that is a revision or, as it is empty, may have been
/// one before it was damaged.
fn is_revision_object(store: &Store, id: &str) -> bool {
    store
        .read_object(id)
        .is_ok_and(|data| data.is_empty() || data.starts_with(b"verso-rev-v1\n"))
}

/// The revisions in `store` whose IDs start with `prefix`, which must be lowercase hex.
pub(super) fn find_revisions(store: &Store, prefix: &str) -> Vec<Revision> {
    // objects/ also holds content blobs, so a name only counts if it parses
    // as a revision. Otherwise a content hash would 500 in read_revision, and
    // a blob sharing a prefix with a revision would make the prefix ambiguous.
    let read = |name: &str| store.read_revision(name).ok();
    if prefix.len() == 64 {
        return read(prefix).into_iter().collect();
    }
    let entries = std::fs::read_dir(store.verso_dir().join("objects"));
    let names = entries
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned());
    names
        .filter(|name| name.starts_with(prefix))
        .filter_map(|name| read(&name))
        .collect()
}

pub(super) fn revision_content(store: &Store, revision: &Revision) -> Result<String> {
    let bytes = store.read_object(&revision.content_hash)?;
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
            snapshot = SyncStatus::Disabled { reason: None };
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
