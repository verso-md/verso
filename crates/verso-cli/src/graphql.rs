//! The daemon's GraphQL API: `/graphql`, over HTTP `POST` and, with the
//! `graphql-transport-ws` subprotocol, WebSocket. Both go through
//! [`crate::guard`] like every other route. What it reports is in
//! [`crate::catalog`].

use async_graphql::http::{WebSocketProtocols, WsMessage};
use async_graphql::{Context, Enum, Object, Schema, SimpleObject, Subscription, ID};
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
use crate::guard::Sessions;
use crate::serve::{run_blocking_store, spawn_blocking, DocMessage, DocMessages, DocRegistry};
use crate::sync::{HeadChange, LastSync, SyncState, Syncer};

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

type DaemonSchema = Schema<Query, Mutation, Subscriptions>;

/// `/graphql`, with no access checks: serve it through
/// [`crate::guard::protect`].
pub(crate) fn router(
    process: Process,
    sessions: Arc<Sessions>,
    registry: Arc<DocRegistry>,
    catalog: Arc<Catalog>,
    syncer: Arc<Syncer>,
) -> Router {
    let schema = Schema::build(Query, Mutation, Subscriptions)
        .data(process)
        .data(registry)
        .data(catalog)
        .data(syncer)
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

/// What this server offers, for clients that also work with others.
#[derive(SimpleObject)]
struct ServerCapabilities {
    /// Lists the documents on this machine: `documents`, `recentActivity`,
    /// `registerDocument` and `daemonEvents`.
    local_documents: bool,
    /// Syncs documents with their servers in the background.
    background_sync: bool,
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
    /// Overlapping edits a merge settled by last-writer-wins, keeping the
    /// newer revision's text.
    lww_count: usize,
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
        DocumentSyncResult {
            document_id: ID(id.to_string()),
            state: report.state,
            head_change: report.change,
            head: report.head,
            remote_head: report.remote_head,
            pushed: report.pushed,
            lww_count: report.lww_count,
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

pub(crate) struct Query;

#[Object]
impl Query {
    async fn capabilities(&self) -> ServerCapabilities {
        ServerCapabilities {
            local_documents: true,
            background_sync: false,
        }
    }

    /// Every document in the index, most recently used first.
    async fn documents(
        &self,
        ctx: &Context<'_>,
        #[graphql(
            default = true,
            desc = "Include documents that are Cold or Missing, not only the Active ones."
        )]
        include_cold: bool,
    ) -> async_graphql::Result<Vec<DocumentSummary>> {
        let mut documents = refreshed(ctx).await?.summaries();
        documents.retain(|d| include_cold || d.is_active());
        Ok(documents)
    }

    /// The latest revisions, comments and suggestions in all documents,
    /// newest first. Leaves out documents that haven't been read yet.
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
        let syncer: &Arc<Syncer> = ctx.data_unchecked();
        let last = syncer.last(&doc_id)?;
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
    /// can't be reached; `state` reports a sync that couldn't finish.
    async fn sync_document(
        &self,
        ctx: &Context<'_>,
        doc_id: ID,
    ) -> async_graphql::Result<DocumentSyncResult> {
        let registry: &Arc<DocRegistry> = ctx.data_unchecked();
        let store = registry
            .store_of(&doc_id)
            .await
            .ok_or("document not found")?;
        let syncer: &Arc<Syncer> = ctx.data_unchecked();
        let catalog: &Arc<Catalog> = ctx.data_unchecked();
        let last = match syncer.sync(&doc_id, &store).await {
            Ok(last) => last,
            Err(e) => {
                // A try that failed partway may still have changed the
                // document, as a retry does after merging.
                run_blocking_store(|| catalog.reread(&doc_id));
                return Err(to_error(e));
            }
        };
        run_blocking_store(|| catalog.synced(&doc_id, last.report.state));
        Ok(DocumentSyncResult::new(&doc_id, last))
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
