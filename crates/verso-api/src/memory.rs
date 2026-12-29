//! A backend that keeps documents in memory: the behavior tests must pass with storage
//! other than files. Also tests for what a backend can do wrong.

use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

use async_graphql::{EmptyMutation, EmptySubscription, Request, Schema, Variables};
use async_trait::async_trait;
use serde_json::{json, Value};
use verso_core::objects::Revision;

use crate::testing::{TestDocument, TestServer};
use crate::*;

#[derive(Default)]
struct Memory {
    capabilities: Capabilities,
    documents: Mutex<Vec<TestDocument>>,
    /// Fail to read this part.
    broken: &'static str,
    /// Change every document, and the order of the list, whenever one is read.
    is_changing: bool,
    log: Mutex<Vec<String>>,
    reads: Arc<Reads>,
}

/// How often histories, revisions and texts were read.
#[derive(Default)]
struct Reads {
    total: AtomicUsize,
    now: AtomicUsize,
    most_at_once: AtomicUsize,
}

impl Reads {
    async fn add(&self) {
        self.total.fetch_add(1, SeqCst);
        let now = self.now.fetch_add(1, SeqCst) + 1;
        self.most_at_once.fetch_max(now, SeqCst);
        // So that others can start.
        tokio::task::yield_now().await;
        self.now.fetch_sub(1, SeqCst);
    }
}

impl Memory {
    fn broken(broken: &'static str) -> Self {
        let capabilities = Capabilities {
            workspace: true,
            remotes: true,
            ..Capabilities::default()
        };
        Memory {
            capabilities,
            broken,
            ..Memory::default()
        }
    }

    fn state(&self, index: usize, want: Selection) -> Option<DocumentState> {
        let mut documents = self.documents.lock().unwrap();
        let document = documents.get(index)?.clone();
        if self.is_changing {
            let changed = &mut documents[index];
            let count = changed.revisions.len();
            let head = changed.head().to_string();
            changed.commit(&[&head], "more", &format!("# {index}, {count}\n"));
        }
        drop(documents);
        let part = |name: &str| match self.broken == name {
            true => Err(ApiError::internal(format!("no {name}"))),
            false => Ok(()),
        };
        let head = document.revisions.last().map(|(r, _)| r.rev_id.clone());
        let text = document.revisions.last().map(|(_, text)| text.clone());
        let text = text.unwrap_or_default();
        Some(DocumentState {
            id: format!("doc-{index}"),
            head,
            filename: "document.md".into(),
            path: None,
            read_only: false,
            title: want
                .title
                .then(|| title_of(&text).unwrap_or("document.md".into())),
            content: (want.content && self.broken != "content").then_some(text),
            writes_as: want.writes_as.then(|| part("writesAs").map(|()| None)),
            contributors: want
                .contributors
                .then(|| part("contributors").map(|()| document.contributors.clone())),
            annotations: want
                .annotations
                .then(|| part("annotations").map(|()| document.annotations.clone())),
            share: want.share.then(|| {
                part("share").map(|()| ShareInfo {
                    shared: false,
                    command: Some("share it".into()),
                })
            }),
            sync_status: want.sync_status.then(|| {
                part("syncStatus").map(|()| SyncStatus {
                    enabled: false,
                    state: SyncStatusState::Disabled,
                    local_head: None,
                    remote_head: None,
                    last_synced_at: None,
                    error: None,
                })
            }),
            revisions: Arc::new(MemoryRevisions {
                revisions: document.revisions,
                broken: self.broken,
                reads: self.reads.clone(),
            }),
        })
    }
}

struct MemoryRevisions {
    revisions: Vec<(Revision, String)>,
    broken: &'static str,
    reads: Arc<Reads>,
}

#[async_trait]
impl Revisions for MemoryRevisions {
    async fn walk(&self, walk: &Walk) -> Result<Vec<Revision>, ApiError> {
        self.reads.add().await;
        if self.broken == "revisions" {
            return Err(ApiError::new(ErrorCode::QueryTooComplex, "too many"));
        }
        let mut read = Vec::new();
        walk.run(|id| {
            assert!(!read.contains(&id.to_string()), "{id} is read twice");
            read.push(id.to_string());
            let found = self.revisions.iter().find(|(r, _)| r.rev_id == id);
            Ok(found.map(|(r, _)| r.clone()))
        })
    }

    async fn find(&self, prefix: &str) -> Result<Vec<Revision>, ApiError> {
        self.reads.add().await;
        let all = self.revisions.iter().map(|(r, _)| r);
        let found = all.filter(|r| r.rev_id.starts_with(prefix));
        Ok(found.cloned().collect())
    }

    async fn contents(&self, revisions: &[Revision]) -> Result<Vec<String>, ApiError> {
        self.reads.add().await;
        if self.broken == "contents" {
            return Err(ApiError::internal("no contents"));
        }
        let text = |revision: &Revision| {
            let mut all = self.revisions.iter();
            let (_, text) = all.find(|(r, _)| r.rev_id == revision.rev_id).unwrap();
            text.clone()
        };
        Ok(revisions.iter().map(text).collect())
    }
}

#[async_trait]
impl DocumentBackend for Memory {
    fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    async fn document(&self, id: &str, want: Selection) -> Result<Option<DocumentState>, ApiError> {
        if self.broken == "document" {
            return Err(ApiError::new(ErrorCode::Forbidden, "not yours"));
        }
        let index = id.strip_prefix("doc-").and_then(|n| n.parse().ok());
        Ok(index.and_then(|index| self.state(index, want)))
    }

    async fn default_document(&self, want: Selection) -> Result<Option<DocumentState>, ApiError> {
        Ok(self.state(0, want))
    }

    async fn documents(&self, want: Selection) -> Result<Vec<DocumentState>, ApiError> {
        assert!(self.capabilities.workspace);
        let count = self.documents.lock().unwrap().len();
        let states = (0..count).filter_map(|i| self.state(i, want));
        let mut states: Vec<_> = states.collect();
        if self.is_changing && want.content {
            states.reverse();
        }
        Ok(states)
    }

    fn log(&self, message: &str) {
        self.log.lock().unwrap().push(message.to_string());
    }
}

struct Server {
    backend: Arc<Memory>,
    schema: Schema<Query, EmptyMutation, EmptySubscription>,
}

impl Server {
    fn new(backend: Memory) -> Self {
        let backend = Arc::new(backend);
        let schema = Schema::build(Query::default(), EmptyMutation, EmptySubscription)
            .data::<Backend>(backend.clone())
            .extension(ReadOnce)
            .finish();
        Server { backend, schema }
    }

    fn with(capabilities: Capabilities) -> Self {
        Server::new(Memory {
            capabilities,
            ..Memory::default()
        })
    }
}

#[async_trait]
impl TestServer for Server {
    async fn add(&self, document: TestDocument) -> Option<String> {
        let mut documents = self.backend.documents.lock().unwrap();
        documents.push(document);
        Some(format!("doc-{}", documents.len() - 1))
    }

    async fn execute(&self, query: &str, variables: Value) -> Value {
        let request = Request::new(query).variables(Variables::from_json(variables));
        serde_json::to_value(self.schema.execute(request).await).unwrap()
    }
}

mod with_nothing_else {
    crate::behavior_tests!(super::Server::with(super::Capabilities::default()));
}

mod with_everything {
    use super::Capabilities;

    crate::behavior_tests!(super::Server::with(Capabilities {
        sync: true,
        workspace: true,
        remotes: true,
        assets_by_revision: true,
    }));
}

/// What `query` gives if the backend can't read `broken`: the data, and the messages of
/// the errors.
async fn with_broken(broken: &'static str, query: &str) -> (Value, Vec<String>) {
    let server = Server::new(Memory::broken(broken));
    let mut document = TestDocument::new("# One\n");
    document.annotations = vec![json!({ "id": "c1", "type": "comment" })];
    server.add(document).await;
    let mut response = server.execute(query, json!({})).await;
    let errors = response["errors"].as_array().cloned().unwrap_or_default();
    let messages = errors
        .iter()
        .map(|e| e["message"].as_str().unwrap().to_string());
    (response["data"].take(), messages.collect())
}

#[tokio::test]
async fn a_part_that_cannot_be_read_is_null_and_keeps_the_rest() {
    for (broken, field) in [
        ("writesAs", "writesAs { name }"),
        ("contributors", "contributors { id }"),
        ("annotations", "comments { id }"),
        ("annotations", "suggestions { id }"),
        ("share", "share { shared }"),
        ("syncStatus", "syncStatus { state }"),
        ("revisions", "revisions { id }"),
        ("contents", "revisions { id content }"),
    ] {
        let query = format!("{{ document(id: \"doc-0\") {{ head x: {field} title }} }}");
        let (data, errors) = with_broken(broken, &query).await;
        assert_eq!(errors.len(), 1, "{field}: {errors:?}");
        let document = &data["document"];
        assert_eq!(document["title"], "One", "{field}");
        // Null, and not left out.
        assert_eq!(document.get("x"), Some(&Value::Null), "{field}: {document}");
    }
}

#[tokio::test]
async fn a_document_that_cannot_be_read_is_null() {
    for (broken, field, message) in [
        ("document", "head", "not yours"),
        (
            "content",
            "content",
            "the server didn't load what the query asks for",
        ),
        ("revisions", "revisionCount", "too many"),
    ] {
        let query = format!("{{ document(id: \"doc-0\") {{ id {field} }} }}");
        let (data, errors) = with_broken(broken, &query).await;
        assert_eq!(data, json!({ "document": null }), "{field}");
        assert_eq!(errors, [message]);
    }
    // The part isn't needed here.
    let query = "{ defaultDocument { id } document(id: \"doc-0\") { id } }";
    let (data, errors) = with_broken("content", query).await;
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(data["defaultDocument"], json!({ "id": "doc-0" }));

    // And a list goes on without it.
    let query = "{ workspaceDocuments { revisionCount } }";
    let (data, errors) = with_broken("revisions", query).await;
    assert_eq!(data, json!({ "workspaceDocuments": [] }));
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test]
async fn what_is_left_out_is_logged() {
    let server = Server::with(Capabilities::default());
    let mut document = TestDocument::new("text\n");
    document.annotations = vec![
        json!({ "id": "c1", "type": "comment" }),
        json!({ "id": "s1", "type": "suggestion" }),
    ];
    let id = server.add(document).await;
    let query = "query($id: ID!) { document(id: $id) { comments { id } suggestions { id } } }";
    server.execute(query, json!({ "id": id })).await;
    let mut log = server.backend.log.lock().unwrap().clone();
    log.sort();
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(log[0].starts_with("document doc-0: left out comment \"c1\": missing field"));
    assert!(log[1].starts_with("document doc-0: left out suggestion \"s1\": missing field"));
}

#[tokio::test]
async fn a_history_with_a_gap_is_an_error() {
    let server = Server::with(Capabilities::default());
    let mut document = TestDocument::new("one\n");
    let first = document.head().to_string();
    let second = document.commit(&[&first], "second", "two\n");
    document.revisions.remove(0);
    let id = server.add(document).await;
    let query = "query($id: ID!, $since: String) { document(id: $id) {
        first: revisions(first: 1) { id }
        all: revisions(since: $since) { id }
    } }";
    for since in [Value::Null, json!(second)] {
        let variables = json!({ "id": id, "since": since });
        let response = server.execute(query, variables).await;
        let expected = json!({ "first": [{ "id": second }], "all": null });
        assert_eq!(response["data"]["document"], expected);
        let error = &response["errors"][0];
        assert_eq!(
            error["message"],
            format!("revision {first} is missing from the document")
        );
        // Not the client's mistake.
        assert!(error["extensions"].get("code").is_none(), "{error}");
    }
}

/// Several selections of one field don't mix what the document was at different times, or
/// several documents.
#[tokio::test]
async fn a_field_that_is_selected_twice_is_read_once() {
    let server = Server::new(Memory {
        is_changing: true,
        ..Memory::broken("")
    });
    for index in 0..2 {
        let text = format!("# {index}, 0\n");
        server.add(TestDocument::new(&text)).await;
    }
    let head = |index: usize| {
        let documents = server.backend.documents.lock().unwrap();
        documents[index].head().to_string()
    };
    let (first, second) = (head(0), head(1));
    let query = "{
        document(id: \"doc-0\") { head }
        ... { document(id: \"doc-0\") { content } }
        document(id: \"doc-0\") { title revisionCount }
    }";
    let found = server.execute(query, json!({})).await;
    let expected = json!({
        "head": first, "content": "# 0, 0\n", "title": "0, 0", "revisionCount": 1,
    });
    assert_eq!(found, json!({ "data": { "document": expected } }));

    let query = "{
        workspaceDocuments { id head }
        workspaceDocuments { content }
        ...More
    }
    fragment More on Query { workspaceDocuments { title } }";
    let changed = head(0);
    let found = server.execute(query, json!({})).await;
    let expected = json!([
        { "id": "doc-1", "head": second, "content": "# 1, 0\n", "title": "1, 0" },
        { "id": "doc-0", "head": changed, "content": "# 0, 1\n", "title": "0, 1" },
    ]);
    assert_eq!(found, json!({ "data": { "workspaceDocuments": expected } }));

    // Under another name, it is another field.
    let query = "{ a: document(id: \"doc-0\") { title } b: document(id: \"doc-1\") { title } }";
    let found = server.execute(query, json!({})).await;
    let expected = json!({ "a": { "title": "0, 2" }, "b": { "title": "1, 1" } });
    assert_eq!(found, json!({ "data": expected }));
}

#[tokio::test]
async fn a_schema_without_the_extension_says_so() {
    let schema = Schema::build(Query::default(), EmptyMutation, EmptySubscription)
        .data::<Backend>(Arc::new(Memory::broken("")))
        .finish();
    for query in [
        "{ document(id: \"x\") { id } }",
        "{ workspaceDocuments { id } }",
    ] {
        let response = schema.execute(query).await;
        assert!(response.errors[0].message.contains("ReadOnce"));
    }
}

/// async-graphql accepts these, but would mix the two in the response.
#[tokio::test]
async fn one_name_for_different_fields_is_an_error() {
    let server = Server::new(Memory::broken(""));
    for text in ["# One\n", "# Two\n"] {
        server.add(TestDocument::new(text)).await;
    }
    for query in [
        "{ x: document(id: \"doc-0\") { id } ... on Query { x: document(id: \"doc-1\") { title } } }",
        "{ x: defaultDocument { id } ... on Query { x: workspaceDocuments { title } } }",
        "{ x: document(id: \"doc-0\") { r: revision(rev: \"00000000\") { id } }
           x: document(id: \"doc-0\") { r: revision(rev: \"11111111\") { content } } }",
        "{ x: document(id: \"doc-0\") { t: title ... on Document { t: filename } } }",
    ] {
        let found = server.execute(query, json!({})).await;
        assert_eq!(found["data"], json!({ "x": null }), "{query}");
        let code = &found["errors"][0]["extensions"]["code"];
        assert_eq!(code, "INVALID_INPUT", "{query}");
    }
}

/// So a server that refuses many texts doesn't refuse a query that skips them.
#[tokio::test]
async fn what_is_skipped_is_not_read() {
    let server = Server::new(Memory::broken("contents"));
    server.add(TestDocument::new("# One\n")).await;
    let query = "query($no: Boolean!) { document(id: \"doc-0\") {
        revisions { message content @include(if: $no) ...Text @include(if: $no) }
    } }
    fragment Text on Revision { content }";
    let found = server.execute(query, json!({ "no": false })).await;
    let expected = json!({ "revisions": [{ "message": "first" }] });
    assert_eq!(found, json!({ "data": { "document": expected } }));
}

#[tokio::test]
async fn revisions_that_are_selected_twice_are_read_once() {
    let server = Server::new(Memory::broken(""));
    let document = TestDocument::new("# One\n");
    let head = document.head().to_string();
    server.add(document).await;
    let query = "query($rev: String!) { document(id: \"doc-0\") {
        revisions { id } revisions { content } ... { revisions { message } }
        revision(rev: $rev) { id } revision(rev: $rev) { content }
    } }";
    let found = server.execute(query, json!({ "rev": head })).await;
    let expected = json!({
        "revisions": [{ "id": head, "content": "# One\n", "message": "first" }],
        "revision": { "id": head, "content": "# One\n" },
    });
    assert_eq!(found, json!({ "data": { "document": expected } }));
    // The history, the one revision, and the texts of each.
    assert_eq!(server.backend.reads.total.load(SeqCst), 4);
}

#[tokio::test]
async fn a_list_counts_several_histories_at_once_and_keeps_its_order() {
    let server = Server::new(Memory::broken(""));
    let count = crate::query::LOADS_AT_ONCE * 2 + 1;
    for _ in 0..count {
        server.add(TestDocument::new("text\n")).await;
    }
    let query = "{ workspaceDocuments { id revisionCount } }";
    let found = server.execute(query, json!({})).await;
    let expected = (0..count).map(|i| json!({ "id": format!("doc-{i}"), "revisionCount": 1 }));
    let expected: Vec<_> = expected.collect();
    assert_eq!(found["data"]["workspaceDocuments"], json!(expected));
    let most = server.backend.reads.most_at_once.load(SeqCst);
    assert_eq!(most, crate::query::LOADS_AT_ONCE);
}
