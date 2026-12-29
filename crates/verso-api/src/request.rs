//! What the resolvers know about the whole request.
//!
//! A query can select a field several times, for example through fragments, and GraphQL
//! merges them into one. async-graphql runs the resolver for each of them, and merges what
//! they give, lists by position. If a document or the list of them changed in between,
//! that would mix two states of a document, or even two documents. So each is read only
//! once in a request, with all that any of these fields selects.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};

use async_graphql::context::QueryEnv;
use async_graphql::extensions::NextPrepareRequest;
use async_graphql::extensions::{Extension, ExtensionContext, ExtensionFactory};
use async_graphql::futures_util::lock::Mutex as AsyncMutex;
use async_graphql::parser::types::{Field, Selection, SelectionSet};
use async_graphql::{Context, Name, QueryPathSegment, Request, ServerResult};
use async_trait::async_trait;

use crate::query::Document;
use crate::{ApiError, ErrorCode};

/// An extension that every schema with [`DocumentQuery`](crate::DocumentQuery) needs. It
/// makes sure that a request doesn't mix several states of a document.
///
/// A subscription is one request for all of its events, so a document that is read through
/// `read_once` would stay as it was at the first event. `documentEvents` will need
/// something else, such as reads that are kept for each event.
pub struct ReadOnce;

impl ExtensionFactory for ReadOnce {
    fn create(&self) -> Arc<dyn Extension> {
        Arc::new(ReadOnce)
    }
}

#[async_trait]
impl Extension for ReadOnce {
    async fn prepare_request(
        &self,
        ctx: &ExtensionContext<'_>,
        request: Request,
        next: NextPrepareRequest<'_>,
    ) -> ServerResult<Request> {
        next.run(ctx, request.data(Reads::default())).await
    }
}

type Documents = Result<Vec<Arc<Document>>, ApiError>;

type Cell<T> = Arc<AsyncMutex<Option<Result<T, ApiError>>>>;

/// What fields of the response gave, by their response paths.
pub(crate) struct Results<T>(Mutex<HashMap<String, Cell<T>>>);

impl<T> Default for Results<T> {
    fn default() -> Self {
        Results(Mutex::default())
    }
}

impl<T: Clone> Results<T> {
    /// What `read` gives, or gave for the same field of the response.
    pub(crate) async fn get(
        &self,
        ctx: &Context<'_>,
        read: impl Future<Output = Result<T, ApiError>>,
    ) -> Result<T, ApiError> {
        let path = response_path(ctx).join(".");
        let cell = self.0.lock().unwrap().entry(path).or_default().clone();
        let mut result = cell.lock().await;
        if result.is_none() {
            *result = Some(read.await);
        }
        result.clone().expect("it was read")
    }
}

#[derive(Default)]
struct Reads {
    documents: Results<Vec<Arc<Document>>>,
    selected: OnceLock<Selected>,
}

/// The documents that `read` gives, or gave for the same field of the response.
pub(crate) async fn read_once(
    ctx: &Context<'_>,
    read: impl Future<Output = Documents>,
) -> Documents {
    let Some(reads) = ctx.data_opt::<Reads>() else {
        return Err(ApiError::internal(
            "the server's schema lacks the extension verso_api::ReadOnce",
        ));
    };
    if let Some(key) = current(ctx).and_then(|field| field.conflict.as_ref()) {
        return Err(ApiError::new(
            ErrorCode::InvalidInput,
            format!("{key:?} is selected as different fields, or with different arguments"),
        ));
    }
    reads.documents.get(ctx, read).await
}

/// Whether the query selects the field `name` of what the current field returns, or of each
/// item if that is a list. `Context::look_ahead` only knows one of the places where the
/// current field is selected.
pub(crate) fn selects(ctx: &Context<'_>, name: &str) -> bool {
    current(ctx).is_some_and(|field| field.names.contains(name))
}

/// All that the query selects of one field of the response.
#[derive(Default)]
struct Selected {
    /// The names of the fields.
    names: HashSet<String>,
    /// The same by their names in the response.
    fields: HashMap<String, Selected>,
    /// A name in the response, of this field or one in it, that is used for different
    /// fields or arguments. GraphQL doesn't allow that, but async-graphql misses it if one
    /// of them is in a fragment.
    conflict: Option<String>,
}

impl Selected {
    fn new(env: &QueryEnv, sets: Vec<&SelectionSet>) -> Self {
        let mut by_key: HashMap<&str, Vec<&Field>> = HashMap::new();
        for field in fields(env, sets) {
            let key = field.response_key().node.as_str();
            by_key.entry(key).or_default().push(field);
        }
        let mut selected = Selected::default();
        for (key, same) in by_key {
            let name = same[0].name.node.as_str();
            // Introspection, which can be nested without end.
            if name.starts_with("__") {
                continue;
            }
            let sets = same.iter().map(|field| &field.selection_set.node);
            let mut field = Selected::new(env, sets.collect());
            if same.iter().any(|other| !is_same(same[0], other)) {
                field.conflict = Some(key.to_string());
            }
            selected
                .names
                .extend(same.iter().map(|f| f.name.node.to_string()));
            selected.conflict = selected.conflict.or_else(|| field.conflict.clone());
            selected.fields.insert(key.to_string(), field);
        }
        selected
    }
}

/// Whether two fields have the same name and arguments, as they are written.
fn is_same(a: &Field, b: &Field) -> bool {
    let in_b = |name: &Name| b.arguments.iter().find(|(other, _)| other.node == *name);
    a.name.node == b.name.node
        && a.arguments.len() == b.arguments.len()
        && a.arguments.iter().all(|(name, value)| {
            in_b(&name.node).is_some_and(|(_, other)| other.node == value.node)
        })
}

/// What the query selects of the current field. Found once for the whole request: a query
/// can have very many fields.
fn current<'a>(ctx: &'a Context<'_>) -> Option<&'a Selected> {
    let reads = ctx.data_opt::<Reads>()?;
    let mut selected = reads.selected.get_or_init(|| {
        let set = &ctx.query_env.operation.node.selection_set.node;
        Selected::new(ctx.query_env, vec![set])
    });
    for key in response_path(ctx) {
        selected = selected.fields.get(key)?;
    }
    Some(selected)
}

/// The fields in `sets`, and in the fragments there. async-graphql has removed those that
/// `@skip` and `@include` leave out.
fn fields<'a>(env: &'a QueryEnv, mut sets: Vec<&'a SelectionSet>) -> Vec<&'a Field> {
    let mut fields = Vec::new();
    let mut seen = HashSet::new();
    while let Some(set) = sets.pop() {
        for selection in &set.items {
            match &selection.node {
                Selection::Field(field) => fields.push(&field.node),
                Selection::InlineFragment(fragment) => sets.push(&fragment.node.selection_set.node),
                Selection::FragmentSpread(spread) => {
                    let name = &spread.node.fragment_name.node;
                    if seen.insert(name) {
                        let fragment = env.fragments.get(name);
                        sets.extend(fragment.map(|f| &f.node.selection_set.node));
                    }
                }
            }
        }
    }
    fields
}

/// The names in the response that lead to the current field, without the positions in
/// lists.
fn response_path<'a>(ctx: &'a Context<'_>) -> Vec<&'a str> {
    let mut path = Vec::new();
    let mut node = ctx.path_node.as_ref();
    while let Some(current) = node {
        if let QueryPathSegment::Name(name) = current.segment {
            path.push(name);
        }
        node = current.parent;
    }
    path.reverse();
    path
}
