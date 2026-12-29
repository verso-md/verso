use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use verso_core::objects::Revision;

use crate::{ApiError, ShareInfo, SyncStatus, Walk, WriteIdentity};

/// How the resolvers find the backend in the data of the schema or the request.
pub type Backend = Arc<dyn DocumentBackend>;

/// Where a server keeps its documents.
///
/// If a server's answers depend on who is asking, it makes a backend for each
/// request that knows that, and checks access in these methods.
#[async_trait]
pub trait DocumentBackend: Send + Sync + 'static {
    fn capabilities(&self) -> Capabilities;

    /// The document `id`, with what `want` asks for, all from the same state of it.
    /// `None` if there is no such document.
    async fn document(&self, id: &str, want: Selection) -> Result<Option<DocumentState>, ApiError>;

    /// The document that a local server shows at `/`, if it has one.
    async fn default_document(&self, want: Selection) -> Result<Option<DocumentState>, ApiError>;

    /// The documents that the server lists. One that can't be read is left out, and
    /// logged. Only called with [`Capabilities::workspace`].
    async fn documents(&self, want: Selection) -> Result<Vec<DocumentState>, ApiError>;

    /// Log a problem that no client is told about, such as a damaged comment. The
    /// message can have text from a document.
    fn log(&self, message: &str);
}

/// What a server supports, as in the type `ServerCapabilities`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Capabilities {
    pub sync: bool,
    pub workspace: bool,
    /// Also `pushToRemote`, which this crate doesn't have yet.
    pub remotes: bool,
    pub assets_by_revision: bool,
}

/// The parts of a [`DocumentState`] that a request needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Selection {
    pub content: bool,
    pub title: bool,
    pub writes_as: bool,
    pub contributors: bool,
    pub annotations: bool,
    /// Never asked for without [`Capabilities::remotes`], like `sync_status`.
    pub share: bool,
    pub sync_status: bool,
}

/// A part of a document that only some requests need: `None` if it wasn't asked
/// for. An error makes only the fields null that need this part.
pub type Loaded<T> = Option<Result<T, ApiError>>;

/// A document at one moment.
pub struct DocumentState {
    pub id: String,
    /// `None` if it has no revision yet.
    pub head: Option<String>,
    pub filename: String,
    pub path: Option<String>,
    pub read_only: bool,
    /// The text as it is now, if asked for.
    pub content: Option<String>,
    /// If asked for. See [`title_of`].
    pub title: Option<String>,
    pub writes_as: Loaded<Option<WriteIdentity>>,
    /// The contributors as they are stored (spec §5), one record for each ID.
    pub contributors: Loaded<Vec<Value>>,
    /// The comments and suggestions, as they are stored (spec §4.2, §4.3).
    pub annotations: Loaded<Vec<Value>>,
    pub share: Loaded<ShareInfo>,
    pub sync_status: Loaded<SyncStatus>,
    pub revisions: Arc<dyn Revisions>,
}

/// The revisions of one document. They never change, so they needn't be read
/// together with the rest of a [`DocumentState`].
#[async_trait]
pub trait Revisions: Send + Sync {
    /// The revisions that `walk` finds, in its order: see [`Walk::run`]. A server
    /// that won't send this many fails with `QUERY_TOO_COMPLEX`.
    async fn walk(&self, walk: &Walk) -> Result<Vec<Revision>, ApiError>;

    /// The revisions whose IDs start with `prefix`, which is 8 to 64 lowercase hex
    /// characters. Two are enough if there are more.
    async fn find(&self, prefix: &str) -> Result<Vec<Revision>, ApiError>;

    /// The texts of `revisions`, in the same order. A server can refuse more than one
    /// with `QUERY_TOO_COMPLEX`.
    async fn contents(&self, revisions: &[Revision]) -> Result<Vec<String>, ApiError>;

    /// How many revisions `head` and its ancestors are.
    async fn count(&self, head: &str) -> Result<usize, ApiError> {
        Ok(self.walk(&Walk::from_head(Some(head))).await?.len())
    }
}

/// A document's title: its first `# ` heading.
pub fn title_of(content: &str) -> Option<String> {
    let line = content.lines().find(|l| l.starts_with("# "))?;
    Some(line.trim_start_matches("# ").to_string())
}
