//! What the resolvers know about the whole request.
//!
//! A query can select a field several times, for example through fragments, and GraphQL
//! merges them into one. async-graphql runs the resolver for each of them, and merges what
//! they give, lists by position. If a document or the list of them changed in between,
//! that would mix two states of a document, or even two documents. So each is read only
//! once in a request, with all that any of these fields selects.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};

use async_graphql::extensions::NextPrepareRequest;
use async_graphql::extensions::{Extension, ExtensionContext, ExtensionFactory};
use async_graphql::futures_util::lock::Mutex as AsyncMutex;
use async_graphql::parser::types::{Field, Selection, SelectionSet};
use async_graphql::{Context, QueryPathSegment, Request, ServerResult};
use async_trait::async_trait;

use crate::query::Document;
use crate::ApiError;

/// An extension that every schema with [`DocumentQuery`](crate::DocumentQuery) needs. It
/// makes sure that a request doesn't mix several states of a document.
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

/// The documents that a request has read, by the response path of the field.
#[derive(Default)]
struct Reads(Mutex<HashMap<String, Arc<AsyncMutex<Option<Documents>>>>>);

/// What `read` gives, or gave for the same field of the response. GraphQL refuses a query
/// that selects one with different arguments.
pub(crate) async fn read_once(
    ctx: &Context<'_>,
    read: impl Future<Output = Documents>,
) -> Documents {
    let Some(reads) = ctx.data_opt::<Reads>() else {
        return Err(ApiError::internal(
            "the server's schema lacks the extension verso_api::ReadOnce",
        ));
    };
    let path = response_path(ctx).join(".");
    let result = reads.0.lock().unwrap().entry(path).or_default().clone();
    let mut result = result.lock().await;
    if result.is_none() {
        *result = Some(read.await);
    }
    result.clone().expect("it was read")
}

/// The names of all fields that the query selects of what the current field returns, or of
/// each item if that is a list. `Context::look_ahead` only knows one of the places
/// where the field is selected.
pub(crate) fn selected<'a>(ctx: &'a Context<'_>) -> HashSet<&'a str> {
    let mut sets = vec![&ctx.query_env.operation.node.selection_set.node];
    for key in response_path(ctx) {
        let fields = fields(ctx, sets).into_iter();
        let same = fields.filter(|field| field.response_key().node == key);
        sets = same.map(|field| &field.selection_set.node).collect();
    }
    let fields = fields(ctx, sets).into_iter();
    fields.map(|field| field.name.node.as_str()).collect()
}

/// The fields in `sets`, and in the fragments there. async-graphql has removed those that
/// `@skip` and `@include` leave out.
fn fields<'a>(ctx: &'a Context<'_>, mut sets: Vec<&'a SelectionSet>) -> Vec<&'a Field> {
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
                        let fragment = ctx.query_env.fragments.get(name);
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
