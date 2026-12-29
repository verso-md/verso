//! The daemon's GraphQL API: `/graphql`, over HTTP `POST` and, with the
//! `graphql-transport-ws` subprotocol, WebSocket. Both go through
//! [`crate::guard`] like every other route. It has the queries of the document
//! API (`verso-api`), for the documents in the index, and the daemon's own, whose
//! answers are in [`crate::catalog`].

use async_graphql::http::{WebSocketProtocols, WsMessage};
use async_graphql::{Context, Enum, MergedObject, Object, Schema, SimpleObject, Subscription, ID};
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket},
        State, WebSocketUpgrade,
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Json, Response},
    routing::get,
    Router,
};
use futures_util::{future, stream, SinkExt, Stream, StreamExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::broadcast::error::RecvError;

use crate::catalog::{
    ActivityItem, Catalog, DaemonEvent, DaemonEventType, DocumentSummary, MAX_ACTIVITY,
};
use crate::coordinator::Coordinator;
use crate::guard::Sessions;
use crate::index;
use crate::serve::{document_api, spawn_blocking, DocMessage, DocMessages, DocRegistry};
use crate::sync::{DiscardedText, HeadChange, LastSync, SyncState};
use verso_api::{Backend, CapabilityFields, DocumentQuery, ReadOnce};

const PROTOCOL: &str = "graphql-transport-ws";

/// The process answering, for `daemonStatus`.
pub(crate) struct Process {
    pub(crate) pid: u32,
    pub(crate) port: u16,
    pub(crate) version: String,
    pub(crate) build_id: String,
    pub(crate) started_at: String,
    pub(crate) started: Instant,
}

/// Whether a request carries the daemon's token, rather than a browser
/// session or (with `--no-auth`) nothing.
struct HasToken(bool);

pub(crate) type DaemonSchema = Schema<Query, Mutation, Subscriptions>;

/// The schema as text, to compare it with the document API in `spec/api/`.
#[cfg(test)]
pub(crate) fn sdl() -> String {
    Schema::build(Query::default(), Mutation, Subscriptions)
        .finish()
        .sdl()
}

/// The daemon's schema with only the document API working, to test that.
#[cfg(test)]
pub(crate) fn with_backend(backend: Backend) -> DaemonSchema {
    Schema::build(Query::default(), Mutation, Subscriptions)
        .data(backend)
        .extension(ReadOnce)
        .finish()
}

/// `/graphql`, with no access checks: serve it through
/// [`crate::guard::protect`].
pub(crate) fn router(
    process: Process,
    sessions: Arc<Sessions>,
    registry: Arc<DocRegistry>,
    catalog: Arc<Catalog>,
    coordinator: Arc<Coordinator>,
) -> Router {
    let schema = Schema::build(Query::default(), Mutation, Subscriptions)
        .data(process)
        .data(document_api::backend(registry.clone()))
        .data(registry)
        .data(catalog)
        .data(coordinator)
        .extension(ReadOnce)
        .finish();
    Router::new()
        // `GET` is for WebSockets only, so a link can't run a mutation.
        .route("/graphql", get(open_socket).post(execute))
        .with_state((schema, sessions))
}

async fn execute(
    State((schema, sessions)): State<(DaemonSchema, Arc<Sessions>)>,
    headers: HeaderMap,
    Json(request): Json<async_graphql::Request>,
) -> Json<async_graphql::Response> {
    let has_token = HasToken(sessions.has_token(&headers));
    Json(schema.execute(request.data(has_token)).await)
}

async fn open_socket(
    State((schema, sessions)): State<(DaemonSchema, Arc<Sessions>)>,
    headers: HeaderMap,
    socket: WebSocketUpgrade,
) -> Response {
    let socket = socket.protocols([PROTOCOL]);
    if socket.selected_protocol().is_none() {
        let error = format!("use the {PROTOCOL} WebSocket subprotocol");
        let body = Json(serde_json::json!({ "error": error }));
        return (StatusCode::BAD_REQUEST, body).into_response();
    }
    let has_token = HasToken(sessions.has_token(&headers));
    socket.on_upgrade(move |socket| serve_socket(socket, schema, has_token))
}

async fn serve_socket(socket: WebSocket, schema: DaemonSchema, has_token: HasToken) {
    let mut data = async_graphql::Data::default();
    data.insert(has_token);
    let (mut sink, stream) = socket.split();
    // Ends when the client is gone, which ends `replies` too.
    let requests = stream
        .take_while(|message| future::ready(message.is_ok()))
        .filter_map(|message| {
            future::ready(match message {
                Ok(message @ (Message::Text(_) | Message::Binary(_))) => Some(message.into_data()),
                _ => None,
            })
        });
    let mut replies =
        async_graphql::http::WebSocket::new(schema, requests, WebSocketProtocols::GraphQLWS)
            .connection_data(data);
    while let Some(reply) = replies.next().await {
        let message = match reply {
            WsMessage::Text(text) => Message::Text(text.into()),
            WsMessage::Close(code, reason) => Message::Close(Some(CloseFrame {
                code,
                reason: reason.into(),
            })),
        };
        if sink.send(message).await.is_err() {
            break;
        }
    }
}

/// What a server supports. Clients hide what isn't there.
#[derive(MergedObject)]
struct ServerCapabilities(CapabilityFields, DaemonCapabilities);

/// The capabilities that only the daemon has.
#[derive(SimpleObject)]
struct DaemonCapabilities {
    /// Lists the documents on this machine: `documents`, `recentActivity`,
    /// `registerDocument` and `daemonEvents`.
    local_documents: bool,
    /// Syncs documents with their servers in the background.
    background_sync: bool,
    /// Can change its list of documents: `setDocumentPinned`,
    /// `setDocumentArchived`, `relocateDocument` and `forgetDocument`.
    document_controls: bool,
}

/// The outcome of a document's sync with its remote.
#[derive(SimpleObject)]
struct DocumentSyncResult {
    document_id: ID,
    state: SyncState,
    head_change: HeadChange,
    /// The current revision's ID afterwards.
    head: Option<String>,
    /// The remote's current revision, as last seen. Null if it has none.
    remote_head: Option<String>,
    /// Whether anything was sent to the remote.
    pushed: bool,
    /// Whether there is something to send that wasn't, because the document
    /// or its remote has `auto_push = false`. Send it with `verso push`.
    unpushed: bool,
    /// Whether there is something to send that wasn't, because the user hasn't
    /// allowed it (`upload` in `documents`).
    held: bool,
    /// Overlapping edits a merge settled by last-writer-wins, keeping the
    /// newer revision's text. A `discardedText` entry with `wholeDocument`
    /// counts as one.
    lww_count: usize,
    /// The revisions that hold the text those edits lost, oldest merge first.
    /// Usually at most one: a sync merges again only when its push loses a
    /// race.
    discarded_text: Vec<DiscardedText>,
    /// Asset files (images) both sides changed, which a merge settled by
    /// last-writer-wins, keeping the later revision's bytes. The other bytes
    /// stay in history.
    asset_conflict_count: usize,
    /// Why the document is `REMOTE_AHEAD` or `CONFLICT`.
    message: Option<String>,
    /// Why the current revision's asset files (images) couldn't all be
    /// written. The next sync tries again.
    asset_restore_error: Option<String>,
    /// For `REMOTE_AHEAD` and `CONFLICT`: the remote's comments and
    /// suggestions that are new or changed, held back until a sync can bring
    /// in the remote's revisions.
    held_back_review_count: usize,
    synced_at: String,
}

impl DocumentSyncResult {
    fn new(id: &str, last: LastSync) -> Self {
        let report = last.report;
        let lww_count = report.lww_count();
        DocumentSyncResult {
            document_id: ID(id.to_string()),
            state: report.state,
            head_change: report.change,
            head: report.head,
            remote_head: report.remote_head,
            pushed: report.pushed,
            unpushed: report.unpushed,
            held: report.held,
            lww_count,
            discarded_text: report.discarded,
            asset_conflict_count: report.asset_conflict_count,
            message: report.message,
            asset_restore_error: report.asset_restore_error,
            held_back_review_count: report.staged.len(),
            synced_at: last.at,
        }
    }
}

#[derive(SimpleObject)]
struct DaemonStatus {
    pid: u32,
    port: u16,
    version: String,
    build_id: String,
    started_at: String,
    uptime_seconds: u64,
    /// Documents in the index, whether or not they are still on disk.
    document_count: usize,
    active_document_count: usize,
    /// Documents that haven't been read yet, whose counts are null.
    unread_document_count: usize,
}

#[derive(MergedObject, Default)]
pub(crate) struct Query(DocumentQuery, DaemonQuery);

#[derive(Default)]
struct DaemonQuery;

#[Object]
impl DaemonQuery {
    /// What this server supports.
    async fn capabilities(&self, ctx: &Context<'_>) -> ServerCapabilities {
        let shared = ctx.data_unchecked::<Backend>().capabilities();
        let own = ["localDocuments", "backgroundSync", "documentControls"];
        ServerCapabilities(
            CapabilityFields::new(shared, &own),
            DaemonCapabilities {
                local_documents: true,
                background_sync: true,
                document_controls: true,
            },
        )
    }

    /// The documents in the index, most recently used first.
    async fn documents(
        &self,
        ctx: &Context<'_>,
        #[graphql(
            default = true,
            desc = "Include documents that are Cold or Missing, not only the Active ones."
        )]
        include_cold: bool,
        #[graphql(default = false, desc = "Include documents that are Excluded.")]
        include_excluded: bool,
        #[graphql(
            default = false,
            desc = "Include documents that are archived. An excluded one needs `includeExcluded` too."
        )]
        include_archived: bool,
    ) -> async_graphql::Result<Vec<DocumentSummary>> {
        let mut documents = refreshed(ctx).await?.summaries();
        documents.retain(|d| {
            // An excluded or archived document isn't Active or Cold, so those
            // two filters are what counts for it.
            match (d.is_excluded(), d.is_archived()) {
                (false, false) => d.is_active() || include_cold,
                (excluded, archived) => {
                    (include_excluded || !excluded) && (include_archived || !archived)
                }
            }
        });
        Ok(documents)
    }

    /// The latest revisions, comments and suggestions in all documents,
    /// newest first. Leaves out documents that are archived or haven't been
    /// read yet.
    async fn recent_activity(
        &self,
        ctx: &Context<'_>,
        #[graphql(default = 30, desc = "At most 50.")] limit: usize,
        #[graphql(
            default = false,
            desc = "Only unresolved comments and pending suggestions."
        )]
        unresolved_only: bool,
    ) -> async_graphql::Result<Vec<ActivityItem>> {
        let limit = limit.min(MAX_ACTIVITY);
        Ok(refreshed(ctx)
            .await?
            .recent_activity(limit, unresolved_only))
    }

    /// The last sync of a document since the daemon started, if any.
    async fn document_sync(&self, ctx: &Context<'_>, doc_id: ID) -> Option<DocumentSyncResult> {
        let coordinator: &Arc<Coordinator> = ctx.data_unchecked();
        let last = coordinator.last(&doc_id)?;
        Some(DocumentSyncResult::new(&doc_id, last))
    }

    async fn daemon_status(&self, ctx: &Context<'_>) -> async_graphql::Result<DaemonStatus> {
        let totals = refreshed(ctx).await?.totals();
        let process: &Process = ctx.data_unchecked();
        Ok(DaemonStatus {
            pid: process.pid,
            port: process.port,
            version: process.version.clone(),
            build_id: process.build_id.clone(),
            started_at: process.started_at.clone(),
            uptime_seconds: process.started.elapsed().as_secs(),
            document_count: totals.documents,
            active_document_count: totals.active,
            unread_document_count: totals.unread,
        })
    }
}

/// The document `id` after a change to it in the index, unless that found no
/// such document (`is_known`).
async fn changed_document(
    ctx: &Context<'_>,
    id: &ID,
    is_known: bool,
) -> async_graphql::Result<DocumentSummary> {
    let summary = refreshed(ctx).await?.summary(id);
    Ok(summary.filter(|_| is_known).ok_or("document not found")?)
}

/// The catalog, brought up to date.
async fn refreshed<'a>(ctx: &Context<'a>) -> async_graphql::Result<&'a Arc<Catalog>> {
    let catalog: &Arc<Catalog> = ctx.data_unchecked();
    let refreshing = catalog.clone();
    spawn_blocking(move || refreshing.refresh())
        .await
        .map_err(to_error)?;
    Ok(catalog)
}

async fn follow(registry: &Arc<DocRegistry>, id: &str) -> anyhow::Result<DocMessages> {
    let (registry, id) = (registry.clone(), id.to_string());
    spawn_blocking(move || registry.follow(&id)).await
}

fn to_error(error: anyhow::Error) -> async_graphql::Error {
    async_graphql::Error::new(format!("{error:#}"))
}

pub(crate) struct Mutation;

#[Object]
impl Mutation {
    /// Add a document to the index, as `verso open` does. Needs the daemon's
    /// token; a browser session isn't enough.
    async fn register_document(
        &self,
        ctx: &Context<'_>,
        #[graphql(desc = "Absolute path of the `.md` file.")] path: String,
    ) -> async_graphql::Result<DocumentSummary> {
        // As for `/daemon/register`. Other local servers are sent the session
        // cookie, and this would let them add files of their choice.
        if !ctx.data::<HasToken>().is_ok_and(|t| t.0) {
            return Err("registerDocument needs the token (see `verso daemon token`)".into());
        }
        let catalog = ctx.data_unchecked::<Arc<Catalog>>().clone();
        spawn_blocking(move || catalog.register(Path::new(&path)))
            .await
            .map_err(to_error)
    }

    /// Sync a document with its remote now: bring in the remote's changes
    /// where that is safe, and send it this document's committed ones.
    /// Uncommitted edits are never sent or overwritten. Fails if the remote
    /// can't be reached, or the document is Excluded; `state` reports a sync
    /// that couldn't finish.
    async fn sync_document(
        &self,
        ctx: &Context<'_>,
        doc_id: ID,
    ) -> async_graphql::Result<DocumentSyncResult> {
        let coordinator: &Arc<Coordinator> = ctx.data_unchecked();
        let last = coordinator.sync_now(&doc_id).await.map_err(to_error)?;
        Ok(DocumentSyncResult::new(&doc_id, last))
    }

    /// Start syncing every Active document, and check the others that have a
    /// remote for changes. Returns true at once; `daemonEvents` reports how
    /// each document's `syncing`, `syncState` and `syncError` change.
    async fn sync_all(&self, ctx: &Context<'_>) -> async_graphql::Result<bool> {
        refreshed(ctx).await?;
        ctx.data_unchecked::<Arc<Coordinator>>().sync_all();
        Ok(true)
    }

    /// Exclude a document from syncing, or include it again. Kept across
    /// restarts. A sync that is already running stops before its next step,
    /// but a push that has begun may still go out.
    async fn set_document_sync_excluded(
        &self,
        ctx: &Context<'_>,
        doc_id: ID,
        excluded: bool,
    ) -> async_graphql::Result<DocumentSummary> {
        let id = doc_id.to_string();
        let is_known = spawn_blocking(move || index::set_excluded(&id, excluded))
            .await
            .map_err(to_error)?;
        changed_document(ctx, &doc_id, is_known).await
    }

    /// Keep a document with a remote among the Active ones however long ago it
    /// was used, or don't. Kept across restarts.
    async fn set_document_pinned(
        &self,
        ctx: &Context<'_>,
        doc_id: ID,
        pinned: bool,
    ) -> async_graphql::Result<DocumentSummary> {
        let id = doc_id.to_string();
        let is_known = spawn_blocking(move || index::set_pinned(&id, pinned))
            .await
            .map_err(to_error)?;
        changed_document(ctx, &doc_id, is_known).await
    }

    /// Archive a document, or bring it back. An archived one is left out of
    /// `documents` (unless `includeArchived`), `recentActivity` and `verso
    /// search`, and isn't synced. Its files stay as they are. Kept across
    /// restarts. A running sync stops as with `setDocumentSyncExcluded`.
    async fn set_document_archived(
        &self,
        ctx: &Context<'_>,
        doc_id: ID,
        archived: bool,
    ) -> async_graphql::Result<DocumentSummary> {
        let id = doc_id.to_string();
        let is_known = spawn_blocking(move || index::set_archived(&id, archived))
            .await
            .map_err(to_error)?;
        changed_document(ctx, &doc_id, is_known).await
    }

    /// Say where a Missing document's files are now. It keeps its `id`. Fails
    /// if the document isn't Missing, or `path` isn't a verso document or is in
    /// the index already. Without the daemon's token, also unless the document
    /// at `path` has the remote that the index has for the Missing one.
    //
    // Other local servers are sent the session cookie, and must not choose
    // which files the daemon serves: see `register_document`.
    async fn relocate_document(
        &self,
        ctx: &Context<'_>,
        doc_id: ID,
        #[graphql(desc = "Path of the `.md` file, absolute or starting with `~/`.")] path: String,
    ) -> async_graphql::Result<DocumentSummary> {
        let has_token = ctx.data::<HasToken>().is_ok_and(|t| t.0);
        let catalog = ctx.data_unchecked::<Arc<Catalog>>().clone();
        spawn_blocking(move || catalog.relocate(&doc_id, &path, !has_token))
            .await
            .map_err(to_error)
    }

    /// Remove a document from the index. Its files stay as they are, and the
    /// next command that writes to it, or `verso open`, adds it again with a
    /// new `id`. Returns true.
    async fn forget_document(&self, ctx: &Context<'_>, doc_id: ID) -> async_graphql::Result<bool> {
        let is_known = spawn_blocking(move || index::forget(&doc_id))
            .await
            .map_err(to_error)?;
        refreshed(ctx).await?;
        if !is_known {
            return Err("document not found".into());
        }
        Ok(true)
    }
}

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
enum DocumentEventType {
    /// Sent first. Changes from here on are reported, so fetch the document
    /// after this.
    Subscribed,
    /// The text or the current revision changed.
    ContentChanged,
    /// Comments or suggestions changed.
    ReviewChanged,
    /// This subscriber missed some events. Fetch the document again.
    EventsMissed,
}

/// A change to one document. One change can send several events.
#[derive(SimpleObject, Debug, Clone)]
struct DocumentEvent {
    #[graphql(name = "type")]
    kind: DocumentEventType,
    document_id: ID,
    /// The current revision's ID, for `CONTENT_CHANGED`.
    head: Option<String>,
}

pub(crate) struct Subscriptions;

#[Subscription(name = "Subscription")]
impl Subscriptions {
    /// Changes to any document.
    async fn daemon_events(&self, ctx: &Context<'_>) -> impl Stream<Item = DaemonEvent> {
        let catalog: &Arc<Catalog> = ctx.data_unchecked();
        let first = DaemonEvent::general(DaemonEventType::Subscribed);
        let events = stream::unfold(catalog.subscribe(), |mut events| async move {
            match events.recv().await {
                Ok(event) => Some((event, events)),
                Err(RecvError::Lagged(_)) => {
                    let missed = DaemonEvent::general(DaemonEventType::EventsMissed);
                    Some((missed, events))
                }
                Err(RecvError::Closed) => None,
            }
        });
        stream::iter([first]).chain(events)
    }

    /// Changes to one document, including to its file as it is edited. Fails
    /// if the document's files can't be watched, and ends if that happens
    /// after the document is moved.
    async fn document_events(
        &self,
        ctx: &Context<'_>,
        doc_id: ID,
    ) -> async_graphql::Result<impl Stream<Item = DocumentEvent>> {
        let registry: Arc<DocRegistry> = ctx.data_unchecked::<Arc<DocRegistry>>().clone();
        let messages = follow(&registry, &doc_id).await.map_err(to_error)?;
        let first = DocumentEvent {
            kind: DocumentEventType::Subscribed,
            document_id: doc_id.clone(),
            head: None,
        };
        let state = (registry, doc_id, messages);
        let events = stream::unfold(state, |(registry, id, mut messages)| async move {
            loop {
                let (kind, head) = match messages.next().await {
                    DocMessage::Json(message) => match message["type"].as_str() {
                        Some("doc") => {
                            let head = message["head"].as_str().map(str::to_string);
                            (DocumentEventType::ContentChanged, head)
                        }
                        Some("comment" | "suggestion" | "review") => {
                            (DocumentEventType::ReviewChanged, None)
                        }
                        _ => continue,
                    },
                    DocMessage::Missed => (DocumentEventType::EventsMissed, None),
                    DocMessage::Replaced => {
                        messages = follow(&registry, &id).await.ok()?;
                        (DocumentEventType::EventsMissed, None)
                    }
                };
                let event = DocumentEvent {
                    kind,
                    document_id: id.clone(),
                    head,
                };
                return Some((event, (registry, id, messages)));
            }
        });
        Ok(stream::iter([first]).chain(events))
    }
}
