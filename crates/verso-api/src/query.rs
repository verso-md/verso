//! The resolvers.
//!
//! async-graphql leaves out a field whose resolver returns an error, and keeps its
//! parent. By GraphQL's rules, the closest parent that can be null has to be null then.
//! So everything that can't be null is loaded before its object is returned, and a
//! field that can fail is an [`OrNull`].

use std::sync::Arc;

use async_graphql::futures_util::{stream, StreamExt};
use async_graphql::{Context, MergedObject, Object, SimpleObject, ID};
use verso_core::objects;

use crate::records;
use crate::request::{read_once, selects, Results};
use crate::types::{Comment, Contributor, Suggestion};
use crate::{
    ApiError, Backend, Capabilities, DocumentBackend, DocumentState, ErrorCode, Loaded, Selection,
    ShareInfo, SyncStatus, Walk, WriteIdentity,
};

/// Null, and with an error if there is one. async-graphql turns an `Err` inside of an
/// `Option` into both.
type OrNull<T> = Option<async_graphql::Result<T>>;

fn or_null<T>(result: Result<Option<T>, ApiError>) -> OrNull<T> {
    result.map_err(ApiError::into_graphql).transpose()
}

/// All queries of the API.
#[derive(MergedObject, Default)]
pub struct Query(CapabilitiesQuery, DocumentQuery);

fn backend<'a>(ctx: &Context<'a>) -> &'a dyn DocumentBackend {
    ctx.data_unchecked::<Backend>().as_ref()
}

#[derive(Default)]
struct CapabilitiesQuery;

#[Object]
impl CapabilitiesQuery {
    /// What this server supports.
    async fn capabilities(&self, ctx: &Context<'_>) -> ServerCapabilities {
        ServerCapabilities(CapabilityFields::new(backend(ctx).capabilities(), &[]))
    }
}

/// What a server supports. Clients hide what isn't there.
#[derive(MergedObject)]
pub struct ServerCapabilities(CapabilityFields);

/// The fields of [`ServerCapabilities`], for a server that has more of them: it merges
/// these and its own into a type with that name.
#[derive(SimpleObject)]
pub struct CapabilityFields {
    /// The names of the features that this server has: those below that are true, and any
    /// that were added to the API later. Clients can ask any server for this list,
    /// whereas asking for a field that a server doesn't know makes the whole query fail.
    features: Vec<String>,
    /// Clients can sync with this server: `createDocument`, `push` and `pull`.
    sync: bool,
    /// Lists its documents in `workspaceDocuments`.
    workspace: bool,
    /// Documents can have a remote: `share`, `syncStatus` and `pushToRemote`.
    remotes: bool,
    /// The address of an image or other asset can name a revision with `?rev=`
    /// (protocol §5.6), so an old revision can be shown with its own images.
    assets_by_revision: bool,
}

impl CapabilityFields {
    /// `more` are the names of features that the server has besides.
    pub fn new(capabilities: Capabilities, more: &[&str]) -> Self {
        let Capabilities {
            sync,
            workspace,
            remotes,
            assets_by_revision,
        } = capabilities;
        let named = [
            ("sync", sync),
            ("workspace", workspace),
            ("remotes", remotes),
            ("assetsByRevision", assets_by_revision),
        ];
        let names = named.iter().filter(|(_, has)| *has).map(|(name, _)| name);
        CapabilityFields {
            features: names.chain(more).map(|name| name.to_string()).collect(),
            sync,
            workspace,
            remotes,
            assets_by_revision,
        }
    }
}

/// The queries for documents: all but `capabilities`, which a server can extend.
#[derive(Default)]
pub struct DocumentQuery;

#[Object]
impl DocumentQuery {
    // As in the sync schema, where it has no description.
    async fn document(&self, ctx: &Context<'_>, id: ID) -> OrNull<Arc<Document>> {
        let read = async {
            let state = backend(ctx).document(&id, selection(ctx)).await?;
            Ok(load(ctx, state).await?.into_iter().collect())
        };
        or_null(
            read_once(ctx, read)
                .await
                .map(|found| found.first().cloned()),
        )
    }

    /// The document that a local server shows at `/`, if it has one, as `verso serve`
    /// does. Null on a hosted server.
    async fn default_document(&self, ctx: &Context<'_>) -> OrNull<Arc<Document>> {
        let read = async {
            let state = backend(ctx).default_document(selection(ctx)).await?;
            Ok(load(ctx, state).await?.into_iter().collect())
        };
        or_null(
            read_once(ctx, read)
                .await
                .map(|found| found.first().cloned()),
        )
    }

    /// The documents that the server lists. Empty without the `workspace` capability.
    /// One that can't be read is left out. Null only with an error.
    async fn workspace_documents(&self, ctx: &Context<'_>) -> OrNull<Vec<Arc<Document>>> {
        if !backend(ctx).capabilities().workspace {
            return Some(Ok(Vec::new()));
        }
        let read = async {
            let states = backend(ctx).documents(selection(ctx)).await?;
            let loads = states.into_iter().map(|state| async {
                let id = state.id.clone();
                load(ctx, Some(state)).await.unwrap_or_else(|e| {
                    backend(ctx).log(&format!("document {id} is left out of the list: {e}"));
                    None
                })
            });
            let loaded = stream::iter(loads.collect::<Vec<_>>()).buffered(LOADS_AT_ONCE);
            Ok(loaded.filter_map(|d| async { d }).collect().await)
        };
        or_null(read_once(ctx, read).await.map(Some))
    }
}

/// How many documents of a list are loaded at the same time.
pub(crate) const LOADS_AT_ONCE: usize = 8;

/// What the current field, a document or a list of them, needs of each document.
fn selection(ctx: &Context<'_>) -> Selection {
    let selected = |name: &str| selects(ctx, name);
    let has_remotes = backend(ctx).capabilities().remotes;
    Selection {
        content: selected("content"),
        title: selected("title"),
        writes_as: selected("writesAs"),
        contributors: selected("contributors"),
        annotations: selected("comments") || selected("suggestions"),
        share: has_remotes && selected("share"),
        sync_status: has_remotes && selected("syncStatus"),
    }
}

/// Check that what can't be null is there, and load the rest of it.
async fn load(
    ctx: &Context<'_>,
    state: Option<DocumentState>,
) -> Result<Option<Arc<Document>>, ApiError> {
    let Some(state) = state else {
        return Ok(None);
    };
    let want = selection(ctx);
    if (want.content && state.content.is_none()) || (want.title && state.title.is_none()) {
        return Err(not_loaded());
    }
    let revision_count = match &state.head {
        _ if !selects(ctx, "revisionCount") => None,
        Some(head) => Some(state.revisions.count(head).await?),
        None => Some(0),
    };
    Ok(Some(Arc::new(Document {
        state,
        revision_count,
        revisions: Results::default(),
    })))
}

/// Only by a mistake in the backend, or in [`selection`].
fn not_loaded() -> ApiError {
    ApiError::internal("the server didn't load what the query asks for")
}

/// A text that can't be null, so it was loaded if it is selected.
fn loaded(text: &Option<String>) -> async_graphql::Result<&str> {
    text.as_deref().ok_or_else(|| not_loaded().into_graphql())
}

pub(crate) struct Document {
    state: DocumentState,
    /// If it is selected.
    revision_count: Option<usize>,
    /// What `revisions` and `revision` gave: a query can select each in several places.
    revisions: Results<Vec<Arc<Revision>>>,
}

fn part<T>(loaded: &Loaded<T>) -> Result<&T, ApiError> {
    match loaded {
        Some(result) => result.as_ref().map_err(Clone::clone),
        None => Err(not_loaded()),
    }
}

// `id`, `head` and `revisionCount` are in the sync schema, where neither they nor the
// type has a description.
#[Object]
impl Document {
    async fn id(&self) -> ID {
        ID(self.state.id.clone())
    }

    async fn head(&self) -> &str {
        self.state.head.as_deref().unwrap_or_default()
    }

    async fn revision_count(&self) -> async_graphql::Result<usize> {
        self.revision_count
            .ok_or_else(|| not_loaded().into_graphql())
    }

    /// The text as it is now, canonicalized (spec §3) on a hosted server. A local server
    /// gives the file as it is on disk, which can have changes that aren't in `head`.
    async fn content(&self) -> async_graphql::Result<&str> {
        loaded(&self.state.content)
    }

    /// The first line that starts with `# `, which a server may shorten, or else a name
    /// for the document, such as its file name or ID.
    async fn title(&self) -> async_graphql::Result<&str> {
        loaded(&self.state.title)
    }

    async fn filename(&self) -> &str {
        &self.state.filename
    }

    /// Path within the directory that the server serves, without `.md`. For the daemon,
    /// that is the whole file system. Relative links to other documents resolve against
    /// it. Null on a hosted server.
    async fn path(&self) -> Option<&str> {
        self.state.path.as_deref()
    }

    /// Whether every write is refused, with `READ_ONLY`.
    async fn read_only(&self) -> bool {
        self.state.read_only
    }

    /// Whom the server attributes this client's writes to: the user who is logged in, or
    /// the author that a local server is set up with. If this isn't null, the server
    /// ignores the name and email in an `AuthorInput`, but not the agent.
    async fn writes_as(&self) -> OrNull<WriteIdentity> {
        or_null(part(&self.state.writes_as).cloned())
    }

    /// The current revision and its ancestors, breadth-first: by the fewest steps from the
    /// current one, and in the order of `parentIds` where a merge has two parents. Null only
    /// with an error. A server that won't send this many fails with `QUERY_TOO_COMPLEX`,
    /// and never leaves any out without saying so.
    async fn revisions(
        &self,
        ctx: &Context<'_>,
        #[graphql(desc = "At most this many, from the start of the list. Must be at least 1.")]
        first: Option<i32>,
        #[graphql(
            desc = "Leave out this revision and all of its ancestors: only what is new since then. \
                    Fails with `INVALID_INPUT` if the document doesn't have it."
        )]
        since: Option<String>,
        #[graphql(
            desc = "Start from these revisions instead of the current one. The order is then by the \
                    fewest steps from the nearest of them, and `since` and `first` apply as usual. \
                    Fails with `INVALID_INPUT` if the document doesn't have one of them.\n\n\
                    To get a long history in parts, pass the `parentIds` that weren't in the parts so \
                    far, and skip revisions that come twice. Stop when there are none left, or when \
                    the list is empty. An empty `from` gives an empty list."
        )]
        from: Option<Vec<String>>,
    ) -> OrNull<Vec<Arc<Revision>>> {
        let revisions = async {
            let walk = Walk::new(self.state.head.as_deref(), first, since, from)?;
            let found = self.state.revisions.walk(&walk).await?;
            self.with_contents(ctx, found).await
        };
        or_null(self.revisions.get(ctx, revisions).await.map(Some))
    }

    /// One revision, by its ID or a prefix of at least 8 characters. Null if the
    /// document has none that matches. Fails with `AMBIGUOUS_REVISION` if several match, and
    /// with `INVALID_INPUT` if `rev` can't be a revision ID.
    async fn revision(&self, ctx: &Context<'_>, rev: String) -> OrNull<Arc<Revision>> {
        let revision = async {
            let is_hex = rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            if !(8..=64).contains(&rev.len()) || !is_hex {
                return Err(ApiError::new(
                    ErrorCode::InvalidInput,
                    format!("not a revision ID, or at least 8 characters of one: {rev:?}"),
                ));
            }
            let found = self.state.revisions.find(&rev).await?;
            if found.len() > 1 {
                return Err(ApiError::new(
                    ErrorCode::AmbiguousRevision,
                    format!("several revisions start with {rev}; use more of the ID"),
                ));
            }
            self.with_contents(ctx, found).await
        };
        let found = self.revisions.get(ctx, revision).await;
        or_null(found.map(|found| found.first().cloned()))
    }

    /// The people and agents who wrote something here, or changed its state. Can include
    /// reserved identities such as `verso-merge` (spec §5.5). A `contributorId` may have
    /// no entry here, so a client needs something to show for it. Null only with an error.
    async fn contributors(&self, ctx: &Context<'_>) -> OrNull<Vec<Contributor>> {
        let contributors = part(&self.state.contributors).map(|all| {
            Some(records::contributors(&self.state.id, all, |problem| {
                self.log_left_out(ctx, "contributor", &problem)
            }))
        });
        or_null(contributors)
    }

    /// All comments and replies, in no particular order, including resolved and deleted
    /// ones. `Comment.threadId` groups them. Null only with an error.
    async fn comments(&self, ctx: &Context<'_>) -> OrNull<Vec<Comment>> {
        let comments = part(&self.state.annotations).map(|all| {
            Some(records::comments(&self.state.id, all, |problem| {
                self.log_left_out(ctx, "comment", &problem)
            }))
        });
        or_null(comments)
    }

    /// All suggestions, in no particular order. Null only with an error.
    async fn suggestions(&self, ctx: &Context<'_>) -> OrNull<Vec<Suggestion>> {
        let suggestions = part(&self.state.annotations).map(|all| {
            Some(records::suggestions(&self.state.id, all, |problem| {
                self.log_left_out(ctx, "suggestion", &problem)
            }))
        });
        or_null(suggestions)
    }

    /// Null without the `remotes` capability.
    async fn share(&self, ctx: &Context<'_>) -> OrNull<ShareInfo> {
        if !backend(ctx).capabilities().remotes {
            return None;
        }
        or_null(part(&self.state.share).cloned().map(Some))
    }

    /// Null without the `remotes` capability.
    async fn sync_status(&self, ctx: &Context<'_>) -> OrNull<SyncStatus> {
        if !backend(ctx).capabilities().remotes {
            return None;
        }
        or_null(part(&self.state.sync_status).cloned().map(Some))
    }
}

impl Document {
    /// `found`, with their texts if the query selects those.
    async fn with_contents(
        &self,
        ctx: &Context<'_>,
        found: Vec<objects::Revision>,
    ) -> Result<Vec<Arc<Revision>>, ApiError> {
        if found.is_empty() || !selects(ctx, "content") {
            let without = |record| {
                Arc::new(Revision {
                    record,
                    content: None,
                })
            };
            return Ok(found.into_iter().map(without).collect());
        }
        let contents = self.state.revisions.contents(&found).await?;
        if contents.len() != found.len() {
            return Err(not_loaded());
        }
        let both = found.into_iter().zip(contents);
        Ok(both
            .map(|(record, content)| {
                Arc::new(Revision {
                    record,
                    content: Some(content),
                })
            })
            .collect())
    }

    fn log_left_out(&self, ctx: &Context<'_>, kind: &str, problem: &str) {
        let id = &self.state.id;
        backend(ctx).log(&format!("document {id}: left out {kind} {problem}"));
    }
}

pub(crate) struct Revision {
    record: objects::Revision,
    /// If it is selected.
    content: Option<String>,
}

#[Object]
impl Revision {
    /// The revision ID (spec §4.1.1).
    async fn id(&self) -> ID {
        ID(self.record.rev_id.clone())
    }

    /// The IDs of zero, one or two revisions, sorted.
    async fn parent_ids(&self) -> &[String] {
        &self.record.parents
    }

    /// A `Contributor.id`, but see `Document.contributors`.
    async fn contributor_id(&self) -> ID {
        ID(self.record.contributor.clone())
    }

    async fn message(&self) -> Option<&str> {
        self.record.message.as_deref()
    }

    /// When it was made, as ISO 8601 in UTC, as is every time in this schema.
    async fn created_at(&self) -> &str {
        &self.record.created_at
    }

    /// SHA256 of `content`, in lowercase hex.
    async fn content_hash(&self) -> &str {
        &self.record.content_hash
    }

    /// The canonical text. Select it for one revision, not for all of `revisions`.
    async fn content(&self) -> async_graphql::Result<&str> {
        loaded(&self.content)
    }
}
