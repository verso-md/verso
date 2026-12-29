use super::*;
use async_graphql::{Request, Variables};
use serde_json::{json, Value};
use verso_api::testing::{TestDocument, TestServer};

/// The documents in a directory, served as `verso serve --workspace` does. One is there
/// from the start.
struct Workspace {
    dir: tempfile::TempDir,
    /// With the daemon's schema.
    is_daemon: bool,
}

impl Workspace {
    fn new(is_daemon: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        Store::init(dir.path(), "first").unwrap();
        Workspace { dir, is_daemon }
    }

    fn registry(&self) -> Arc<DocRegistry> {
        let root = self.dir.path();
        DocRegistry::workspace(discover_workspace(root).unwrap(), root)
    }
}

/// Write `document` into a new store in `dir`.
fn write(dir: &Path, stem: &str, document: &TestDocument) -> Arc<Store> {
    let store = Store::init(dir, stem).unwrap();
    for (revision, text) in &document.revisions {
        store
            .store_object(&revision.content_hash, text.as_bytes())
            .unwrap();
        store.store_revision(revision).unwrap();
        store.overwrite_working_copy(text).unwrap();
        store.write_head(&revision.rev_id).unwrap();
    }
    let lines = document.contributors.iter().map(|c| format!("{c}\n"));
    let path = store.verso_dir().join("contributors.jsonl");
    std::fs::write(path, lines.collect::<String>()).unwrap();
    for record in &document.annotations {
        store.append_comment(&record.to_string()).unwrap();
    }
    Arc::new(store)
}

fn request(query: &str, variables: Value) -> Request {
    Request::new(query).variables(Variables::from_json(variables))
}

#[async_trait]
impl TestServer for Workspace {
    async fn add(&self, document: TestDocument) -> Option<String> {
        let stem = format!("doc{}", self.registry().list().len());
        write(self.dir.path(), &stem, &document);
        let doc = self.registry().find_by_path(&stem);
        Some(doc.unwrap().local_id.clone())
    }

    async fn execute(&self, query: &str, variables: Value) -> Value {
        let (registry, request) = (self.registry(), request(query, variables));
        let response = match self.is_daemon {
            true => {
                let schema = crate::graphql::with_backend(backend(registry));
                schema.execute(request).await
            }
            false => schema(registry).execute(request).await,
        };
        serde_json::to_value(response).unwrap()
    }
}

mod serve {
    verso_api::behavior_tests!(super::Workspace::new(false));
}

mod daemon {
    verso_api::behavior_tests!(super::Workspace::new(true));
}

/// Send a query to `/graphql` in `verso serve`'s router, or a `GET` for a REST route.
async fn send(registry: &Arc<DocRegistry>, query: &str) -> Value {
    use tower::ServiceExt;
    let request = match query.strip_prefix("GET ") {
        Some(path) => axum::http::Request::get(path).body(axum::body::Body::empty()),
        None => axum::http::Request::post("/graphql")
            .header(header::CONTENT_TYPE, "application/json")
            .body(json!({ "query": query }).to_string().into()),
    };
    let router = build_serve_router(registry.clone());
    let response = router.oneshot(request.unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{query}");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX);
    serde_json::from_slice(&body.await.unwrap()).unwrap()
}

#[tokio::test]
async fn the_text_is_the_file_with_its_uncommitted_changes() {
    let dir = tempfile::tempdir().unwrap();
    let store = write(dir.path(), "notes", &TestDocument::new("# Old\n"));
    store.overwrite_working_copy("# New  title\r\n").unwrap();
    let mut config = store.read_config().unwrap();
    config.author = Some(verso_core::store::AuthorConfig {
        name: "Bob".into(),
        email: "Bob@Example.com".into(),
    });
    store.write_config(&config).unwrap();
    let registry = DocRegistry::single(store.clone());

    let query = "{ defaultDocument {
        id head content title filename path readOnly
        writesAs { contributorId name email }
        revision(rev: \"HEAD\") { content }
    } }";
    let head = store.read_head().unwrap().unwrap();
    let found = send(&registry, &query.replace("HEAD", &head)).await;
    let rest = send(&registry, "GET /api/doc").await;
    let id = registry.default_doc().unwrap().local_id.clone();
    let expected = json!({
        "id": id,
        "head": head,
        "content": "# New  title\r\n",
        "title": "New  title",
        "filename": "notes.md",
        "path": "notes",
        "readOnly": false,
        "writesAs": {
            "contributorId": objects::compute_contributor_id("bob@example.com"),
            "name": "Bob",
            "email": "Bob@Example.com",
        },
        "revision": { "content": "# Old\n" },
    });
    assert_eq!(found, json!({ "data": { "defaultDocument": expected } }));
    for field in ["head", "content", "title", "filename", "path"] {
        assert_eq!(rest[field], expected[field], "{field}");
    }
    assert_eq!(rest["local_id"], expected["id"]);
    assert_eq!(rest["author"]["id"], expected["writesAs"]["contributorId"]);
}

/// The home page asks this, and takes an error without a path for a server that isn't the
/// daemon (`getCapabilities` in `ui/src/lib/daemonApi.ts`).
#[tokio::test]
async fn the_daemons_capabilities_are_unknown_fields() {
    let dir = tempfile::tempdir().unwrap();
    let store = write(dir.path(), "notes", &TestDocument::new("text\n"));
    let query = "{ capabilities { localDocuments backgroundSync documentControls } }";
    let found = send(&DocRegistry::single(store), query).await;
    let error = &found["errors"][0];
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains("Unknown field \"localDocuments\""),
        "{found}"
    );
    assert!(error.get("path").is_none(), "{found}");
}

#[tokio::test]
async fn an_author_is_unknown_or_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let store = write(dir.path(), "notes", &TestDocument::new("text\n"));
    let registry = DocRegistry::single(store.clone());
    let query = "{ defaultDocument { title writesAs { name } } }";
    let expected = json!({ "defaultDocument": { "title": "notes.md", "writesAs": null } });
    let found = send(&registry, query).await;
    assert_eq!(found, json!({ "data": expected }));

    // Writes fail then, so this isn't the same as having no author.
    std::fs::write(store.verso_dir().join("config.toml"), "[author").unwrap();
    let found = send(&registry, query).await;
    assert_eq!(found["data"], expected);
    let error = &found["errors"][0];
    // With the reason.
    let message = error["message"].as_str().unwrap();
    assert!(
        message.starts_with("failed to parse config.toml: "),
        "{message}"
    );
    assert_eq!(error["path"], json!(["defaultDocument", "writesAs"]));
}

#[tokio::test]
async fn the_default_document_and_the_list_depend_on_what_is_served() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let query = "{
        capabilities { features workspace remotes }
        defaultDocument { path }
        workspaceDocuments { path title }
    }";
    let a = write(root, "a", &TestDocument::new("# A\n"));
    let (one, all) = (
        json!({ "path": "a" }),
        json!([{ "path": "a", "title": "A" }]),
    );
    // The daemon's documents come and go, so none is always at `/`.
    let daemon = DocRegistry::daemon_under(root);
    for (registry, default, listed) in [
        (DocRegistry::single(a), &one, &json!([])),
        (
            DocRegistry::workspace(discover_workspace(root).unwrap(), root),
            &one,
            &all,
        ),
        (daemon, &Value::Null, &json!([])),
    ] {
        let found = send(&registry, query).await["data"].take();
        assert_eq!(found["defaultDocument"], *default, "{found}");
        assert_eq!(found["workspaceDocuments"], *listed, "{found}");
        let has_list = registry.scope != ServeScope::Single;
        assert_eq!(found["capabilities"]["workspace"], has_list);
        let features = match has_list {
            true => json!(["workspace", "assetsByRevision"]),
            false => json!(["assetsByRevision"]),
        };
        // Not `remotes`, as `pushToRemote` is missing.
        assert_eq!(found["capabilities"]["features"], features);
    }

    write(root, "b", &TestDocument::new("# B\n"));
    let both = discover_workspace(root).unwrap();
    let all = json!([{ "path": "a", "title": "A" }, { "path": "b", "title": "B" }]);
    for (registry, default) in [
        (DocRegistry::new(both.clone(), ServeScope::Folder), &one),
        // `/` is the list.
        (DocRegistry::workspace(both, root), &Value::Null),
    ] {
        let found = send(&registry, query).await["data"].take();
        assert_eq!(found["defaultDocument"], *default);
        assert_eq!(found["workspaceDocuments"], all);
    }
}

#[tokio::test]
async fn a_document_without_its_file_is_left_out_of_the_list() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "a", &TestDocument::new("# A\n"));
    let b = write(root, "b", &TestDocument::new("# B\n"));
    let registry = DocRegistry::workspace(discover_workspace(root).unwrap(), root);
    std::fs::remove_file(b.working_copy_path()).unwrap();

    let found = send(&registry, "{ workspaceDocuments { title } }").await;
    let listed = json!({ "workspaceDocuments": [{ "title": "A" }] });
    assert_eq!(found, json!({ "data": listed }));

    let id = registry.find_by_path("b").unwrap().local_id.clone();
    let query = format!("{{ document(id: \"{id}\") {{ id content }} }}");
    let found = send(&registry, &query).await;
    assert_eq!(found["data"], json!({ "document": null }));
    let message = found["errors"][0]["message"].as_str().unwrap();
    assert!(message.contains("failed to read working copy"), "{message}");
    // The rest of it is still there.
    let query = format!("{{ document(id: \"{id}\") {{ revisions {{ message }} }} }}");
    let found = send(&registry, &query).await;
    let expected = json!({ "document": { "revisions": [{ "message": "first" }] } });
    assert_eq!(found, json!({ "data": expected }));
}

/// What `/graphql` has once `remotes` is true, and `GET /api/share` and
/// `GET /api/sync-status` have now.
#[tokio::test]
async fn the_backend_reads_where_a_document_stands_with_its_remote() {
    let dir = tempfile::tempdir().unwrap();
    let mut document = TestDocument::new("one\n");
    let first = document.head().to_string();
    let second = document.commit(&[&first], "second", "two\n");
    let store = write(dir.path(), "notes", &document);
    let registry = DocRegistry::single(store);
    let doc = registry.default_doc().unwrap();
    let want = Selection {
        share: true,
        sync_status: true,
        ..Selection::default()
    };
    let read = || async {
        let state = backend(registry.clone()).default_document(want).await;
        let state = state.unwrap().unwrap();
        (
            state.share.unwrap().unwrap(),
            state.sync_status.unwrap().unwrap(),
        )
    };
    let (share, status) = read().await;
    assert!(!share.shared);
    assert!(share.command.unwrap().starts_with("verso share "));
    assert_eq!(status.state, SyncStatusState::Disabled);
    assert!(!status.enabled);

    *doc.sync.write().await = SyncStatus::Idle {
        interval_millis: 0,
        last_sync_at: None,
        last_event: None,
    };
    *doc.remote_head.lock().await = Some(first.clone());
    let (_, status) = read().await;
    assert!(status.enabled);
    assert_eq!(status.state, SyncStatusState::Ahead);
    assert_eq!(status.local_head, Some(second));
    assert_eq!(status.remote_head, Some(first));
}

#[tokio::test]
async fn a_damaged_revision_is_not_taken_for_a_mistake_in_the_request() {
    let dir = tempfile::tempdir().unwrap();
    let document = TestDocument::new("one\n");
    let store = write(dir.path(), "notes", &document);
    let head = document.head();
    let registry = DocRegistry::single(store.clone());
    std::fs::write(store.verso_dir().join("objects").join(head), "").unwrap();
    let query = format!("{{ defaultDocument {{ revisions(since: \"{head}\") {{ id }} }} }}");
    let found = send(&registry, &query).await;
    let error = &found["errors"][0];
    assert!(error["message"].as_str().unwrap().contains("truncated"));
    assert!(!crate::error_code::ErrorCode::is_present(error), "{error}");
}

/// Nor for one that isn't there.
#[tokio::test]
async fn a_damaged_revision_is_not_missing() {
    let dir = tempfile::tempdir().unwrap();
    let document = TestDocument::new("one\n");
    let store = write(dir.path(), "notes", &document);
    let head = document.head();
    let registry = DocRegistry::single(store.clone());
    let objects = store.verso_dir().join("objects");
    let stored = std::fs::read_to_string(objects.join(head)).unwrap();
    // A file that is being written isn't a revision.
    std::fs::write(objects.join(format!("{}.tmp", &head[..10])), "").unwrap();
    let find = |rev: String| {
        let query =
            format!("{{ defaultDocument {{ revision(rev: \"{rev}\") {{ id content }} }} }}");
        let registry = &registry;
        async move { send(registry, &query).await }
    };
    let found = find(head[..8].to_string()).await;
    assert_eq!(found["data"]["defaultDocument"]["revision"]["id"], *head);

    for damaged in [
        String::new(),
        stored.replace("first", "other"),
        stored.replace("verso-rev-v1", "verso-rev-v?"),
    ] {
        std::fs::write(objects.join(head), damaged).unwrap();
        for rev in [head, &head[..8]] {
            let found = find(rev.to_string()).await;
            let expected = json!({ "defaultDocument": { "revision": null } });
            assert_eq!(found["data"], expected);
            let error = &found["errors"][0];
            assert!(error["message"].as_str().unwrap().contains(head), "{found}");
            assert!(!crate::error_code::ErrorCode::is_present(error), "{error}");
        }
    }
    std::fs::remove_dir_all(&objects).unwrap();
    let found = find(head[..8].to_string()).await;
    let expected = json!({ "defaultDocument": { "revision": null } });
    assert_eq!(found, json!({ "data": expected }));
    std::fs::write(&objects, "").unwrap();
    let found = find(head[..8].to_string()).await;
    let message = found["errors"][0]["message"].as_str().unwrap();
    assert!(
        message.starts_with("failed to list the revisions: "),
        "{message}"
    );
}

/// They are read several at a time, but listed in the order of their paths.
#[tokio::test]
async fn a_long_list_keeps_its_order() {
    let dir = tempfile::tempdir().unwrap();
    let paths: Vec<_> = (0..READS_AT_ONCE * 2 + 1)
        .map(|i| format!("d{i:02}"))
        .collect();
    for path in &paths {
        write(dir.path(), path, &TestDocument::new("text\n"));
    }
    let registry = DocRegistry::workspace(discover_workspace(dir.path()).unwrap(), dir.path());
    let found = send(&registry, "{ workspaceDocuments { path } }").await;
    let expected: Vec<_> = paths.iter().map(|path| json!({ "path": path })).collect();
    assert_eq!(found["data"]["workspaceDocuments"], json!(expected));
}

#[test]
fn only_so_many_messages_are_remembered() {
    let dir = tempfile::tempdir().unwrap();
    let store = write(dir.path(), "notes", &TestDocument::default());
    let backend = WorkingCopies {
        registry: DocRegistry::single(store),
        logged: Mutex::default(),
    };
    for i in 0..MAX_LOGGED + 5 {
        backend.log(&format!("message {i}"));
        backend.log(&format!("message {i}"));
    }
    assert_eq!(backend.logged.lock().unwrap().len(), 5);
}

/// `HEAD` and the parents of a revision come from files that others can have written.
#[tokio::test]
async fn a_head_or_parent_cannot_name_another_file() {
    let dir = tempfile::tempdir().unwrap();
    let store = write(dir.path(), "notes", &TestDocument::new("one\n"));
    // A revision, but outside of objects/.
    let head = store.read_head().unwrap().unwrap();
    let outside = dir.path().join("outside");
    std::fs::copy(store.verso_dir().join("objects").join(&head), &outside).unwrap();
    let outside = outside.to_str().unwrap();
    assert!(read_revision(&store, outside).unwrap().is_none());

    std::fs::write(store.verso_dir().join("HEAD"), outside).unwrap();
    let registry = DocRegistry::single(store);
    let expected = format!("revision {outside} is missing from the document");
    for (query, data) in [
        (
            "{ defaultDocument { revisionCount } }",
            json!({ "defaultDocument": null }),
        ),
        (
            "{ defaultDocument { revisions { id } } }",
            json!({ "defaultDocument": { "revisions": null } }),
        ),
    ] {
        let found = send(&registry, query).await;
        assert_eq!(found["data"], data);
        assert_eq!(found["errors"][0]["message"], *expected);
    }
}

#[tokio::test]
async fn a_text_that_looks_like_a_revision_is_not_one() {
    let dir = tempfile::tempdir().unwrap();
    let document = TestDocument::new("verso-rev-v1\ntext\n");
    let store = write(dir.path(), "notes", &document);
    let registry = DocRegistry::single(store);
    let hash = &document.revisions[0].0.content_hash;
    for rev in [&hash[..], &hash[..8]] {
        let query = format!("{{ defaultDocument {{ revision(rev: \"{rev}\") {{ id }} }} }}");
        let expected = json!({ "defaultDocument": { "revision": null } });
        assert_eq!(send(&registry, &query).await, json!({ "data": expected }));
    }
}

#[test]
fn a_content_hash_cannot_name_another_file() {
    let dir = tempfile::tempdir().unwrap();
    let document = TestDocument::new("one\n");
    let store = write(dir.path(), "notes", &document);
    let mut revision = document.revisions[0].0.clone();
    assert_eq!(revision_content(&store, &revision).unwrap(), "one\n");
    revision.content_hash = "../config.toml".into();
    let error = revision_content(&store, &revision).unwrap_err();
    assert!(
        error.to_string().contains("invalid content hash"),
        "{error}"
    );
}

#[tokio::test]
async fn a_contributor_has_the_last_name_and_any_agent() {
    let dir = tempfile::tempdir().unwrap();
    let mut document = TestDocument::new("one\n");
    let bob = |name: &str, more: Value| {
        let mut record = json!({ "id": "b", "name": name, "email": "bob@example.com" });
        let more = more.as_object().unwrap().clone();
        record.as_object_mut().unwrap().extend(more);
        record
    };
    document.contributors = vec![
        bob("Bob", json!({ "agent": "helper" })),
        bob("Rob", json!({})),
    ];
    let store = write(dir.path(), "notes", &document);
    let registry = DocRegistry::single(store);
    let query = "{ defaultDocument { contributors { id name email agent } } }";
    let found = send(&registry, query).await;
    let rest = send(&registry, "GET /api/contributors").await;
    assert_eq!(found["data"]["defaultDocument"]["contributors"], rest);
    assert_eq!(rest, json!([bob("Rob", json!({ "agent": "helper" }))]));
}

/// The page can still show them, next to an error for the document.
#[tokio::test]
async fn rest_lists_do_not_need_the_head() {
    let dir = tempfile::tempdir().unwrap();
    let mut document = TestDocument::new("one\n");
    document.annotations = vec![
        json!({ "id": "c", "type": "comment" }),
        json!({ "id": "s", "type": "suggestion" }),
    ];
    let store = write(dir.path(), "notes", &document);
    let head = store.verso_dir().join("HEAD");
    std::fs::remove_file(&head).unwrap();
    std::fs::create_dir(&head).unwrap();
    assert!(store.read_head().is_err());
    let registry = DocRegistry::single(store);
    let comments = send(&registry, "GET /api/comments").await;
    assert_eq!(comments.as_array().unwrap().len(), 2);
    let suggestions = send(&registry, "GET /api/suggestions").await;
    assert_eq!(suggestions, json!([{ "id": "s", "type": "suggestion" }]));
    let contributors = send(&registry, "GET /api/contributors").await;
    assert_eq!(contributors[0]["name"], "Alice");
}

#[test]
fn a_document_in_use_can_be_tried_again() {
    let held = std::io::Error::new(std::io::ErrorKind::TimedOut, "locked");
    let code = to_api_error(anyhow::Error::from(held)).code;
    assert_eq!(code, Some(ErrorCode::Busy));
    assert_eq!(to_api_error(anyhow::anyhow!("other")).code, None);
}
