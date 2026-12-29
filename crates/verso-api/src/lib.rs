//! The document API of a verso server, `spec/api/verso.graphqls`, as resolvers over
//! any storage. `spec/api/README.md` has the rules that they follow.
//!
//! A server implements [`DocumentBackend`], puts it into its schema or, if it
//! depends on who is asking, into each request, and serves [`Query`]:
//!
//! ```
//! # use std::sync::Arc;
//! # use async_graphql::{EmptyMutation, EmptySubscription, Schema};
//! fn schema(
//!     backend: impl verso_api::DocumentBackend,
//! ) -> Schema<verso_api::Query, EmptyMutation, EmptySubscription> {
//!     Schema::build(verso_api::Query::default(), EmptyMutation, EmptySubscription)
//!         .data::<verso_api::Backend>(Arc::new(backend))
//!         .extension(verso_api::ReadOnce)
//!         .finish()
//! }
//! ```
//!
//! A server whose schema has more in it merges [`DocumentQuery`] into its own query
//! type, and [`CapabilityFields`] into its own `ServerCapabilities`. It needs the
//! extension [`ReadOnce`] too: documents can't be read without it.
//!
//! **This is a part of the API so far:** reading documents. The mutations and
//! `documentEvents` are still to come.
//!
//! With the feature `testing`, `testing` has behavior tests that any server can run
//! against itself.

mod backend;
mod error;
mod history;
#[cfg(test)]
mod memory;
mod query;
mod records;
mod request;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod types;

pub use backend::{
    title_of, Backend, Capabilities, DocumentBackend, DocumentState, Loaded, Revisions, Selection,
};
pub use error::{ApiError, ErrorCode};
pub use history::Walk;
pub use query::{CapabilityFields, DocumentQuery, Query, ServerCapabilities};
pub use request::ReadOnce;
pub use types::{ShareInfo, SyncStatus, SyncStatusState, WriteIdentity};
