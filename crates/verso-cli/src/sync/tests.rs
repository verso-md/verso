//! Tests of [`super`] against an in-process remote that keeps its document
//! in a store of its own and, like the hosted server, refuses pushes that aren't
//! fast-forwards. A refused push changes nothing that it stores (protocol
//! §3.2). It ignores the file name in every push, so no test covers that.

use super::*;
use axum::extract::ws::Message;
use base64::Engine as _;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use verso_core::annotations::{same_type, to_storage_json};
use verso_core::objects::{
    compute_asset_hash, is_reserved_contributor, AssetEntry, Contributor, Revision,
};
use verso_core::store::RemoteConfig;

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

// ---------------------------------------------------------------------------
// Replicas
// ---------------------------------------------------------------------------

pub(crate) fn contributor(name: &str) -> Contributor {
    let email = format!("{}@example.com", name.to_lowercase());
    Contributor {
        id: verso_core::objects::compute_contributor_id(&email),
        name: name.to_string(),
        email,
        agent: None,
    }
}

/// Record `store`'s document in the index, and return its ID.
pub(crate) fn register(store: &Store) -> String {
    let doc = (store.working_copy_path(), store.stem.clone());
    crate::index::register(&[doc]).unwrap().remove(0).local_id
}

/// A store named `doc` in a directory of its own under `root`.
fn replica(root: &Path, name: &str) -> Store {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    Store::init(&dir, "doc").unwrap()
}

/// Record `text` (with `assets`) as a revision on top of `parents`, as
/// `who`, without touching HEAD or the file.
pub(crate) fn revision(
    store: &Store,
    parents: &[&str],
    who: &Contributor,
    text: &str,
    assets: Vec<AssetEntry>,
) -> String {
    if !store
        .read_contributors()
        .unwrap()
        .iter()
        .any(|c| c.id == who.id)
    {
        store.append_contributor(who).unwrap();
    }
    let canonical = canon::canonicalize(text);
    let content_hash = canon::content_hash(&canonical);
    store
        .store_object(&content_hash, canonical.as_bytes())
        .unwrap();
    let mut parents: Vec<String> = parents.iter().map(|p| p.to_string()).collect();
    parents.sort();
    let rev_id = Revision::compute_id(&parents, &who.id, Some("edit"), &content_hash, &assets);
    store
        .store_revision(&Revision {
            rev_id: rev_id.clone(),
            parents,
            contributor: who.id.clone(),
            message: Some("edit".to_string()),
            content_hash,
            assets,
            created_at: crate::time::now_iso8601(),
            session: None,
        })
        .unwrap();
    rev_id
}

/// Commit `text` on top of HEAD, as `verso commit` would.
pub(crate) fn commit(store: &Store, who: &Contributor, text: &str) -> String {
    commit_with_assets(store, who, text, Vec::new())
}

fn commit_with_assets(
    store: &Store,
    who: &Contributor,
    text: &str,
    assets: Vec<AssetEntry>,
) -> String {
    let head = store.read_head().unwrap();
    let parents: Vec<&str> = head.iter().map(String::as_str).collect();
    let id = revision(store, &parents, who, text, assets);
    store
        .overwrite_working_copy(&canon::canonicalize(text))
        .unwrap();
    store.write_head(&id).unwrap();
    id
}

/// A copy of `from`'s history, contributors and file in a new replica.
pub(crate) fn clone(from: &Store, root: &Path, name: &str) -> Store {
    let store = replica(root, name);
    store.copy_objects_from(from).unwrap();
    for c in from.read_contributors().unwrap() {
        store.append_contributor(&c).unwrap();
    }
    let head = from.read_head().unwrap().unwrap();
    store
        .overwrite_working_copy(&from.read_working_copy().unwrap())
        .unwrap();
    store.write_head(&head).unwrap();
    store
}

pub(crate) fn comment(id: &str, rev: &str, who: &Contributor) -> Value {
    json!({
        "id": id, "type": "comment", "thread_id": id, "parent_comment_id": null,
        "contributor": who.id, "body": "a note",
        "created_at": "2026-01-01T00:00:00.000Z",
        "last_modified": "2026-01-01T00:00:00.000Z",
        "anchor": { "rev": rev, "start": 7, "end": 13, "exact": "Second",
                    "prefix": "First\n\n", "suffix": " line.\n" },
        "status": "active", "resolved_at": null, "resolved_by": null, "deleted_at": null,
    })
}

fn suggestion(id: &str, rev: &str, who: &Contributor) -> Value {
    json!({
        "id": id, "type": "suggestion", "contributor": who.id, "replacement": "2nd",
        "created_at": "2026-01-01T00:00:00.000Z",
        "last_modified": "2026-01-01T00:00:00.000Z",
        "anchor": { "rev": rev, "start": 7, "end": 13, "exact": "Second",
                    "prefix": "First\n\n", "suffix": " line.\n" },
        "status": "pending", "applied_at": null, "applied_in_rev": null,
    })
}

fn ids(store: &Store) -> Vec<String> {
    let mut ids: Vec<String> = store
        .read_comments()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

pub(crate) fn set_auto_resolve(store: &Store, on: bool) {
    let mut config = store.read_config().unwrap();
    config.merge.auto_resolve = on;
    store.write_config(&config).unwrap();
}

/// HEAD, the file, and `comments.jsonl`, to check a sync left them alone.
pub(crate) fn snapshot(store: &Store) -> (Option<String>, String, String) {
    let comments = std::fs::read_to_string(store.verso_dir().join("comments.jsonl")).unwrap();
    (
        store.read_head().unwrap(),
        std::fs::read_to_string(store.working_copy_path()).unwrap(),
        comments,
    )
}

/// Every file in `store`, to check later that none has changed.
fn files(store: &Store) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![store.verso_dir()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                found.insert(path, bytes);
            }
        }
    }
    found
}

pub(crate) const BASE: &str = "# Doc\n\nFirst\n\nSecond line.\n\nThird.\n";

// ---------------------------------------------------------------------------
// The remote
// ---------------------------------------------------------------------------

type PushHook = Box<dyn FnOnce(&Store) + Send>;

struct RemoteDoc {
    store: Store,
    /// Runs once, before the next push is handled: another replica's push.
    before_push: Option<PushHook>,
    pushes: usize,
    pulls: usize,
    /// `documentSyncStates` queries.
    checks: usize,
    /// The error that pushes are refused with, if they are.
    refusal: Option<Value>,
    /// How the next push fails, if it does.
    failure: Option<Failure>,
    /// Pushes are stored, but answered with this instead of the new head.
    /// `null` leaves `head` out.
    wrong_head: Option<Value>,
    /// The input of the last push, whatever became of it.
    last_push: Value,
    /// The error for a push that is not a fast-forward, instead of the old
    /// text without a code.
    conflict: Option<Value>,
    /// Sends a message to every WebSocket.
    events: tokio::sync::broadcast::Sender<()>,
    /// Whether it accepts WebSockets.
    has_sockets: bool,
}

/// A push that fails without being refused. The error is the same for both,
/// so the client doesn't know which one it was (protocol §3.2).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Failure {
    /// The push was stored in full. Only the answer went missing.
    Stored,
    NotStored,
}

#[derive(Clone)]
pub(crate) struct Remote(Arc<Mutex<RemoteDoc>>);

impl Remote {
    pub(crate) fn store(&self) -> Store {
        let state = self.0.lock().unwrap();
        Store::open_for_file(&state.store.working_copy_path()).unwrap()
    }

    pub(crate) fn head(&self) -> String {
        self.store().read_head().unwrap().unwrap()
    }

    pub(crate) fn pushes(&self) -> usize {
        self.0.lock().unwrap().pushes
    }

    pub(crate) fn pulls(&self) -> usize {
        self.0.lock().unwrap().pulls
    }

    pub(crate) fn checks(&self) -> usize {
        self.0.lock().unwrap().checks
    }

    pub(crate) fn sockets(&self) -> usize {
        self.0.lock().unwrap().events.receiver_count()
    }

    pub(crate) fn refuse_pushes(&self, why: Option<&str>) {
        self.0.lock().unwrap().refusal = why.map(|why| json!({ "message": why }));
    }

    pub(crate) fn fail_next_push(&self, failure: Failure) {
        self.0.lock().unwrap().failure = Some(failure);
    }

    /// Refuse WebSockets from now on.
    pub(crate) fn without_sockets(self) -> Self {
        self.0.lock().unwrap().has_sockets = false;
        self
    }

    /// Tell WebSocket clients that the document changed.
    pub(crate) fn announce(&self) {
        let _ = self.0.lock().unwrap().events.send(());
    }

    pub(crate) fn before_next_push(&self, hook: impl FnOnce(&Store) + Send + 'static) {
        self.0.lock().unwrap().before_push = Some(Box::new(hook));
    }
}

/// Serve `store` as the document `doc123456789`, and make it the `origin`
/// of each of `replicas`.
pub(crate) async fn serve_remote(store: Store, replicas: &[&Store]) -> Remote {
    let remote = Remote(Arc::new(Mutex::new(RemoteDoc {
        store,
        before_push: None,
        pushes: 0,
        pulls: 0,
        checks: 0,
        refusal: None,
        failure: None,
        wrong_head: None,
        last_push: Value::Null,
        conflict: None,
        events: tokio::sync::broadcast::channel(16).0,
        has_sockets: true,
    })));
    let state = remote.clone();
    let app = axum::Router::new().route(
        "/graphql",
        axum::routing::post(move |axum::Json(req): axum::Json<Value>| {
            let state = state.clone();
            async move { axum::Json(answer(&state, &req)) }
        }),
    );
    let state = remote.clone();
    let app = app.route(
        "/d/doc123456789/api/ws",
        axum::routing::get(move |ws: axum::extract::WebSocketUpgrade| async move {
            use axum::response::IntoResponse;
            let mut events = {
                let state = state.0.lock().unwrap();
                if !state.has_sockets {
                    return axum::http::StatusCode::NOT_FOUND.into_response();
                }
                state.events.subscribe()
            };
            ws.on_upgrade(|mut socket| async move {
                // Goes quiet, as the server does, unless it is answered.
                socket.send(Message::Ping("hi".into())).await.unwrap();
                match socket.recv().await {
                    Some(Ok(Message::Pong(_))) => {}
                    _ => return,
                }
                loop {
                    tokio::select! {
                        event = events.recv() => {
                            let text = json!({"type": "review"}).to_string();
                            if event.is_err() || socket.send(text.into()).await.is_err() {
                                return;
                            }
                        }
                        message = socket.recv() => if !matches!(message, Some(Ok(_))) { return },
                    }
                }
            })
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for store in replicas {
        let mut config = store.read_config().unwrap();
        config.remotes.insert(
            "origin".to_string(),
            RemoteConfig {
                url: url.clone(),
                doc_id: "doc123456789".to_string(),
                ..Default::default()
            },
        );
        store.write_config(&config).unwrap();
    }
    // For the daemon, as after `verso share`.
    consent::set_up(&url, "doc123456789").unwrap();
    consent::decide(&[(&url, "doc123456789")], true).unwrap();
    remote
}

fn answer(remote: &Remote, req: &Value) -> Value {
    let query = req["query"].as_str().unwrap_or_default();
    let input = &req["variables"]["input"];
    let mut state = remote.0.lock().unwrap();
    if query.contains("push(") {
        if let Some(hook) = state.before_push.take() {
            hook(&state.store);
        }
        state.pushes += 1;
        state.last_push = input.clone();
        if let Some(error) = &state.refusal {
            return json!({ "data": null, "errors": [error] });
        }
        let failure = state.failure.take();
        let failed = json!({ "data": null, "errors": [{ "message": "internal error" }] });
        if failure == Some(Failure::NotStored) {
            return failed;
        }
        match push(&state.store, input) {
            Ok(head) => {
                let _ = state.events.send(());
                if failure == Some(Failure::Stored) {
                    return failed;
                }
                let mut result = json!({ "head": head, "revisionCount": 1 });
                match &state.wrong_head {
                    Some(Value::Null) => drop(result.as_object_mut().unwrap().remove("head")),
                    Some(wrong) => result["head"] = wrong.clone(),
                    None => {}
                }
                json!({ "data": { "push": result } })
            }
            Err(e) => {
                let message = format!("{e:#}");
                let error = match &state.conflict {
                    Some(error) if message.starts_with("not a fast-forward") => error.clone(),
                    _ => json!({ "message": message }),
                };
                json!({ "data": null, "errors": [error] })
            }
        }
    } else if query.contains("documentSyncStates") {
        state.checks += 1;
        let digest = compute_comments_digest(&state.store.read_comments().unwrap());
        json!({ "data": { "documentSyncStates": [{
            "docId": "doc123456789",
            "head": state.store.read_head().unwrap(),
            "commentsDigest": digest,
        }] } })
    } else if query.contains("pull(") {
        state.pulls += 1;
        json!({ "data": { "pull": pull(&state.store, input) } })
    } else {
        let head = state.store.read_head().unwrap().unwrap_or_default();
        json!({ "data": { "document": { "head": head } } })
    }
}

/// `head` and its ancestors, each looked up with `read`.
fn history(head: &str, read: impl Fn(&str) -> Result<Revision>) -> Result<Vec<Revision>> {
    let mut seen = std::collections::HashSet::new();
    let mut next = vec![head.to_string()];
    let mut found = Vec::new();
    while let Some(id) = next.pop() {
        if seen.insert(id.clone()) {
            let rev = read(&id)?;
            next.extend(rev.parents.iter().cloned());
            found.push(rev);
        }
    }
    Ok(found)
}

fn pull(store: &Store, input: &Value) -> Value {
    let strings = |v: &Value| -> Vec<String> {
        let items = v.as_array().cloned().unwrap_or_default();
        items
            .iter()
            .filter_map(|s| Some(s.as_str()?.to_string()))
            .collect()
    };
    let have = strings(&input["have"]);
    let have_blobs = strings(&input["haveAssetHashes"]);
    let Some(head) = store.read_head().unwrap() else {
        let none: [Value; 0] = [];
        return json!({
            "head": "", "objects": none, "comments": none, "suggestions": none,
            "assetBlobs": none, "contributors": none,
        });
    };
    let revisions = history(&head, |id| store.read_revision(id)).unwrap();
    let objects: Vec<Value> = revisions
        .iter()
        .filter(|r| !have.contains(&r.rev_id))
        .map(|r| {
            json!({
                "revisionData": r.to_storage_format(),
                "contentBlob": B64.encode(store.read_object(&r.content_hash).unwrap()),
            })
        })
        .collect();
    let mut blobs = Vec::new();
    for asset in revisions.iter().flat_map(|r| &r.assets) {
        if !have_blobs.contains(&asset.hash)
            && !blobs.iter().any(|b: &Value| b["hash"] == *asset.hash)
        {
            let data = store.read_asset_blob(&asset.hash).unwrap();
            blobs.push(
                json!({ "hash": asset.hash, "size": data.len(), "content": B64.encode(data) }),
            );
        }
    }
    let (suggestions, comments): (Vec<Value>, Vec<Value>) = store
        .read_comments()
        .unwrap()
        .into_iter()
        .partition(|r| r["type"] == "suggestion");
    json!({
        "head": head,
        "objects": objects,
        "comments": comments,
        "suggestions": suggestions,
        "assetBlobs": blobs,
        "contributors": store.read_contributors().unwrap(),
    })
}

/// Checks all of a push before it stores any of it, so that a refused one
/// changes nothing.
fn push(store: &Store, input: &Value) -> Result<String> {
    let new_head = input["newHead"].as_str().context("no newHead")?;
    let mut revisions = BTreeMap::new();
    for object in input["objects"].as_array().context("no objects")? {
        let rev = Revision::from_storage_format_strict(object["revisionData"].as_str().unwrap())?;
        let content = B64.decode(object["contentBlob"].as_str().unwrap())?;
        let hash = canon::content_hash(std::str::from_utf8(&content)?);
        anyhow::ensure!(hash == rev.content_hash, "bad content {hash}");
        revisions.insert(rev.rev_id.clone(), (rev, content));
    }
    let history = history(new_head, |id| match revisions.get(id) {
        Some((rev, _)) => Ok(rev.clone()),
        None => store.read_revision(id),
    })?;
    if let Some(head) = store.read_head()? {
        anyhow::ensure!(
            history.iter().any(|rev| rev.rev_id == head),
            "not a fast-forward: the server's head is {head}"
        );
    }
    let mut blobs = BTreeMap::new();
    for blob in input["assetBlobs"].as_array().context("no assetBlobs")? {
        let data = B64.decode(blob["content"].as_str().unwrap())?;
        let hash = blob["hash"].as_str().unwrap();
        anyhow::ensure!(compute_asset_hash(&data).0 == hash, "bad blob {hash}");
        blobs.insert(hash, data);
    }
    for asset in history.iter().flat_map(|rev| &rev.assets) {
        anyhow::ensure!(
            blobs.contains_key(asset.hash.as_str()) || store.asset_blob_exists(&asset.hash),
            "missing blob {}",
            asset.hash
        );
    }
    let mut contributors = Vec::new();
    for c in input["contributors"]
        .as_array()
        .context("no contributors")?
    {
        let c: Contributor = serde_json::from_value(c.clone())?;
        let is_valid =
            c.id.len() == 16 && c.id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        anyhow::ensure!(is_valid, "invalid contributor ID {:?}", c.id);
        let agent = c.agent.as_deref();
        anyhow::ensure!(
            agent.is_none_or(cli::is_valid_agent),
            "invalid agent {agent:?}"
        );
        contributors.push(c);
    }
    let incoming = [
        input["comments"].as_array().cloned().unwrap_or_default(),
        input["suggestions"].as_array().cloned().unwrap_or_default(),
    ]
    .concat();
    let known = store.read_contributors()?;
    let mut records = store.read_comments()?;
    for record in &incoming {
        let id = &record["id"];
        // Only a record without the field is accepted (spec §4.2.1).
        if let Some(who) = record.get("contributor") {
            let mut registered = known.iter().chain(&contributors);
            let is_known = |who| is_reserved_contributor(who) || registered.any(|c| c.id == who);
            anyhow::ensure!(
                who.as_str().is_some_and(is_known),
                "unknown contributor {who}"
            );
        }
        let mut others = records.iter().chain(&incoming);
        anyhow::ensure!(
            others.all(|r| r["id"] != *id || same_type(r, record)),
            "{id} is both a comment and a suggestion"
        );
    }

    for (rev, content) in revisions.values() {
        store.store_object(&rev.content_hash, content)?;
        store.store_revision(rev)?;
    }
    for (hash, data) in &blobs {
        store.store_asset_blob(hash, data)?;
    }
    for c in contributors.iter().filter(|c| !known.contains(c)) {
        // Like the hosted server, the incoming record replaces the stored one,
        // except that a stored `agent` is kept (by `read_contributors`).
        store.append_contributor(c)?;
    }
    for i in merge_annotations(&mut records, &incoming) {
        store.append_comment(&to_storage_json(&records[i]))?;
    }
    store.write_head(new_head)?;
    Ok(new_head.to_string())
}

/// A replica `a` with one commit, the remote holding the same, and the
/// temporary directory they are in.
pub(crate) async fn setup() -> (tempfile::TempDir, Store, Remote) {
    let tmp = tempfile::tempdir().unwrap();
    let a = replica(tmp.path(), "a");
    commit(&a, &contributor("Ann"), BASE);
    let server = clone(&a, tmp.path(), "server");
    let remote = serve_remote(server, &[&a]).await;
    (tmp, a, remote)
}

/// What another replica's push of `text`, on top of the remote's head,
/// leaves on the remote.
pub(crate) fn push_from_elsewhere(remote: &Remote, text: &str) -> String {
    let server = remote.store();
    let head = remote.head();
    let id = revision(&server, &[&head], &contributor("Bob"), text, Vec::new());
    server.write_head(&id).unwrap();
    id
}

/// [`sync_document_with`], with only `asset_retry`.
async fn sync_document(
    store: &Store,
    remote_name: &str,
    asset_retry: Option<AssetRetry>,
) -> Result<SyncReport> {
    let options = SyncOptions {
        asset_retry,
        ..Default::default()
    };
    sync_document_with(store, remote_name, options, |_| {}).await
}

/// Ann's commit here and Bob's on the remote, changing the same line. Ann's is
/// strictly later, so it wins: on equal timestamps the revision IDs decide.
fn ours_and_theirs(a: &Store, remote: &Remote) -> (String, String) {
    let theirs = push_from_elsewhere(remote, &BASE.replace("Second line.", "Theirs."));
    let pushed_at = remote.store().read_revision(&theirs).unwrap().created_at;
    while crate::time::now_iso8601() <= pushed_at {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let text = BASE.replace("Second line.", "Ours.");
    (commit(a, &contributor("Ann"), &text), theirs)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn up_to_date_sync_pushes_nothing() {
    let (_tmp, a, remote) = setup().await;
    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Synced);
    assert_eq!(report.change, HeadChange::Unchanged);
    assert!(!report.pushed);
    assert_eq!(remote.pushes(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn clean_copy_fast_forwards() {
    let (_tmp, a, remote) = setup().await;
    let theirs = BASE.replace("Third.", "Third, edited.");
    let r2 = push_from_elsewhere(&remote, &theirs);

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Synced);
    assert_eq!(report.change, HeadChange::FastForward);
    assert_eq!(a.read_head().unwrap().as_deref(), Some(r2.as_str()));
    assert_eq!(a.read_working_copy().unwrap(), theirs);
    assert!(!report.pushed);
}

/// Two revisions of the remote edit one side of the commented text each. The comment stays
/// attached, as it does where they were committed, also if the sync has to merge.
#[tokio::test(flavor = "multi_thread")]
async fn comments_are_reanchored_to_each_revision() {
    for is_merge in [false, true] {
        let (_tmp, a, remote) = setup().await;
        let mut note = comment("c1c1c1c1c1c1c1c1", &remote.head(), &contributor("Ann"));
        let start = BASE.find("line").unwrap();
        note["anchor"] = json!({
            "rev": remote.head(), "start": start, "end": start + 4, "exact": "line",
            "prefix": "Second ", "suffix": ".",
        });
        a.append_comment(&to_storage_json(&note)).unwrap();
        if is_merge {
            let ours = BASE.replace("First", "1st");
            commit(&a, &contributor("Ann"), &ours);
        }
        push_from_elsewhere(&remote, &BASE.replace("Second line", "2nd line"));
        let theirs = BASE.replace("Second line.", "2nd line, edited.");
        push_from_elsewhere(&remote, &theirs);

        let report = sync_document(&a, "origin", None).await.unwrap();
        let change = [HeadChange::FastForward, HeadChange::Merge][usize::from(is_merge)];
        assert_eq!(report.change, change);
        let text = a.read_working_copy().unwrap();
        assert!(text.contains("2nd line, edited."), "{text}");
        let now = &a.read_comments().unwrap()[0];
        assert_eq!(now["anchor_state"], "attached", "{now}");
        assert_eq!(now["anchor"]["suffix"], ", edited.\n\nThird.\n", "{now}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn local_commits_are_pushed_but_not_uncommitted_edits() {
    let (_tmp, a, remote) = setup().await;
    let ours = BASE.replace("First", "First, committed");
    let l2 = commit(&a, &contributor("Ann"), &ours);
    std::fs::write(a.working_copy_path(), format!("{ours}\nNot committed.\n")).unwrap();

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Synced);
    assert!(report.pushed);
    assert_eq!(remote.head(), l2);
    let server = remote.store();
    let text = server.read_object(&server.read_revision(&l2).unwrap().content_hash);
    assert!(!String::from_utf8(text.unwrap())
        .unwrap()
        .contains("Not committed"));
    // The edit is still only on disk.
    assert!(a.read_working_copy().unwrap().contains("Not committed."));
    assert_eq!(a.read_head().unwrap().as_deref(), Some(l2.as_str()));
}

#[tokio::test(flavor = "multi_thread")]
async fn dirty_copy_is_remote_ahead_and_untouched() {
    let (_tmp, a, remote) = setup().await;
    let r2 = push_from_elsewhere(&remote, &BASE.replace("Third.", "3rd."));
    let server = remote.store();
    let bob = contributor("Bob");
    server
        .append_comment(&to_storage_json(&comment("c1c1c1c1c1c1c1c1", &r2, &bob)))
        .unwrap();
    std::fs::write(a.working_copy_path(), format!("{BASE}\nMine.\n")).unwrap();
    let before = snapshot(&a);

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::RemoteAhead);
    assert_eq!(report.change, HeadChange::Unchanged);
    assert!(!report.pushed);
    assert_eq!(
        snapshot(&a),
        before,
        "HEAD, the file and comments are unchanged"
    );
    // The remote's revision is stored for later, and its comment held back.
    assert!(a.read_revision(&r2).is_ok());
    let staged: Vec<&str> = report
        .staged
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(staged, ["c1c1c1c1c1c1c1c1"]);
    assert_eq!(remote.pushes(), 0);

    // Once the edit is committed, the next sync merges, and writes the comment.
    commit(&a, &contributor("Ann"), &format!("{BASE}\nMine.\n"));
    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Synced);
    assert_eq!(report.change, HeadChange::Merge);
    assert!(report.staged.is_empty());
    let text = a.read_working_copy().unwrap();
    assert!(text.contains("3rd.") && text.contains("Mine."), "{text}");
    assert_eq!(ids(&a), ["c1c1c1c1c1c1c1c1"]);
    assert_eq!(remote.head(), a.read_head().unwrap().unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn dirty_and_diverged_is_remote_ahead() {
    let (_tmp, a, remote) = setup().await;
    push_from_elsewhere(&remote, &BASE.replace("Third.", "3rd."));
    commit(&a, &contributor("Ann"), &BASE.replace("First", "1st"));
    std::fs::write(a.working_copy_path(), "# Doc\n\nRewritten.\n").unwrap();
    let before = snapshot(&a);

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::RemoteAhead);
    assert_eq!(snapshot(&a), before);
    assert_eq!(remote.pushes(), 0, "a push would be refused anyway");
}

#[tokio::test(flavor = "multi_thread")]
async fn unrelated_histories_are_a_conflict() {
    let (_tmp, a, remote) = setup().await;
    // The remote's document starts over, from a history of its own.
    let server = remote.store();
    let other = revision(&server, &[], &contributor("Bob"), "# Other\n", Vec::new());
    server.write_head(&other).unwrap();
    let before = snapshot(&a);

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Conflict);
    let message = report.message.unwrap();
    assert!(message.contains("unrelated"), "{message}");
    let command = format!("`verso merge --allow-unrelated doc.md {}`", &other[..12]);
    assert!(message.contains(&command), "{message}");
    assert_eq!(snapshot(&a), before);
    assert!(!a.read_working_copy().unwrap().contains("<<<<<<<"));
    assert_eq!(remote.pushes(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_edits_without_auto_resolve_are_a_conflict() {
    let (_tmp, a, remote) = setup().await;
    set_auto_resolve(&a, false);
    push_from_elsewhere(&remote, &BASE.replace("Second line.", "Theirs."));
    commit(
        &a,
        &contributor("Ann"),
        &BASE.replace("Second line.", "Ours."),
    );
    let before = snapshot(&a);

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Conflict);
    assert!(report.message.unwrap().contains("auto_resolve"));
    assert_eq!(snapshot(&a), before);
    assert_eq!(remote.pushes(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn edits_that_dont_overlap_merge_without_auto_resolve() {
    let (_tmp, a, remote) = setup().await;
    set_auto_resolve(&a, false);
    push_from_elsewhere(&remote, &BASE.replace("Third.", "3rd."));
    commit(&a, &contributor("Ann"), &BASE.replace("First", "1st"));

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Synced);
    assert_eq!(report.change, HeadChange::Merge);
    assert_eq!(report.lww_count(), 0);
    assert!(report.pushed);
    let text = a.read_working_copy().unwrap();
    assert!(text.contains("1st") && text.contains("3rd."), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_edits_with_auto_resolve_merge_without_markers() {
    let (_tmp, a, remote) = setup().await;
    push_from_elsewhere(&remote, &BASE.replace("Second line.", "Theirs."));
    commit(
        &a,
        &contributor("Ann"),
        &BASE.replace("Second line.", "Ours."),
    );

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Synced);
    assert_eq!(report.change, HeadChange::Merge);
    assert!(report.pushed);
    let text = a.read_working_copy().unwrap();
    assert!(
        !text.contains("<<<<<<<") && !text.contains(">>>>>>>"),
        "{text}"
    );
    let head = a.read_head().unwrap().unwrap();
    assert_eq!(remote.head(), head);
    assert_eq!(a.read_revision(&head).unwrap().parents.len(), 2);
}

/// The one of `revs` whose text isn't in the working copy.
fn losing<'a>(a: &Store, revs: [&'a str; 2]) -> &'a str {
    let kept = verso_core::canon::content_hash(&a.read_working_copy().unwrap());
    let lost: Vec<_> = revs
        .into_iter()
        .filter(|r| a.read_revision(r).unwrap().content_hash != kept)
        .collect();
    assert_eq!(lost.len(), 1, "exactly one side should have lost");
    lost[0]
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merge_that_discards_text_names_the_losing_revision() {
    let (_tmp, a, remote) = setup().await;
    let (ours, theirs) = ours_and_theirs(&a, &remote);

    let report = sync_document(&a, "origin", None).await.unwrap();
    let expected = DiscardedText {
        rev_id: losing(&a, [&ours, &theirs]).to_string(),
        lww_count: 1,
        whole_document: false,
    };
    assert_eq!(report.discarded, [expected]);

    let text = describe_discarded(&report.discarded, Path::new("/my docs/doc.md"));
    let rev = &report.discarded[0].rev_id[..12];
    assert!(text.contains("1 overlapping edit(s)"), "{text}");
    let command = format!("recover with: verso show '/my docs/doc.md' {rev}\n");
    assert!(text.contains(&command), "{text}");
}

/// Spec §8.2.1: past the edit distance cap, one side's whole document is kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_over_the_cap_is_reported_as_the_whole_document() {
    for auto_resolve in [true, false] {
        let (_tmp, a, remote) = setup().await;
        set_auto_resolve(&a, auto_resolve);
        let added: String = (0..=verso_core::merge::MAX_LINE_EDIT_DISTANCE)
            .map(|i| format!("- item {i}\n"))
            .collect();
        // The two sides' edits don't overlap.
        let theirs = push_from_elsewhere(&remote, &format!("{BASE}\n{added}"));
        let ours = commit(&a, &contributor("Ann"), &BASE.replace("First", "1st"));

        let report = sync_document(&a, "origin", None).await.unwrap();
        if !auto_resolve {
            assert_eq!(report.state, SyncState::Conflict);
            assert!(report.discarded.is_empty());
            let message = report.message.unwrap();
            assert!(message.contains("whole document"), "{message}");
            assert!(!message.contains("edit(s)"), "{message}");
            continue;
        }
        let expected = DiscardedText {
            rev_id: losing(&a, [&ours, &theirs]).to_string(),
            lww_count: 1,
            whole_document: true,
        };
        assert_eq!(report.discarded, [expected]);
        let text = describe_discarded(&report.discarded, Path::new("doc.md"));
        assert!(text.contains("whole document"), "{text}");
        assert!(!text.contains("overlapping"), "{text}");
        assert!(text.contains("recover with: verso show doc.md "), "{text}");
    }
}

/// A push that loses a race makes the sync merge again: both merges' losers
/// are named.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_that_merges_twice_names_both_losers() {
    let (_tmp, a, remote) = setup().await;
    // "Ours." has to win the first merge: if "Theirs." did, Bob's next edit
    // would replace it without a conflict.
    let (_, theirs) = ours_and_theirs(&a, &remote);
    remote.before_next_push(|server| {
        let head = server.read_head().unwrap().unwrap();
        let text = BASE.replace("Second line.", "Theirs again.");
        let id = revision(server, &[&head], &contributor("Bob"), &text, Vec::new());
        server.write_head(&id).unwrap();
    });

    let mut applied = Vec::new();
    let options = SyncOptions::default();
    let report = sync_document_with(&a, "origin", options, |r| {
        applied.extend(r.discarded.clone());
    })
    .await
    .unwrap();
    assert_eq!(report.discarded.len(), 2, "{:?}", report.discarded);
    assert_eq!(report.discarded, applied);
    assert_eq!(report.lww_count(), 2);
    assert_eq!(report.discarded[0].rev_id, theirs);
}

/// Another replica pushed the same merge, and a commit on top of it, first:
/// the retry fast-forwards, and the merge's loser is still named.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_then_a_fast_forward_names_the_losing_revision() {
    let (_tmp, a, remote) = setup().await;
    let (ours, theirs) = ours_and_theirs(&a, &remote);
    let local = Store::open_for_file(&a.working_copy_path()).unwrap();
    let commit = ours.clone();
    remote.before_next_push(move |server| {
        let merge = local.read_head().unwrap().unwrap();
        for id in [&commit, &merge] {
            let rev = local.read_revision(id).unwrap();
            let text = local.read_object(&rev.content_hash).unwrap();
            server.store_object(&rev.content_hash, &text).unwrap();
            server.store_revision(&rev).unwrap();
        }
        let text = format!("{}\nMore.\n", local.read_working_copy().unwrap());
        let id = revision(server, &[&merge], &contributor("Bob"), &text, Vec::new());
        server.write_head(&id).unwrap();
    });

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.change, HeadChange::FastForward);
    assert_eq!(a.read_head().unwrap().unwrap(), remote.head());
    let [lost] = &report.discarded[..] else {
        panic!("{:?}", report.discarded);
    };
    assert!([ours, theirs].contains(&lost.rev_id));
}

/// The merge stays when the push after it fails, and the next sync has
/// nothing to merge, so the error is what names the losing revision.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_push_still_names_the_losing_revision() {
    let (_tmp, a, remote) = setup().await;
    let (ours, theirs) = ours_and_theirs(&a, &remote);
    remote.before_next_push(|server| std::fs::remove_dir_all(server.verso_dir()).unwrap());

    let id = register(&a);
    let err = Syncer::default()
        .sync(&id, &a, SyncRequest::default())
        .await
        .unwrap_err();
    let err = format!("{err:#}");
    assert!(err.starts_with("push failed: "), "{err}");
    let rev = losing(&a, [&ours, &theirs]);
    assert!(
        err.contains(&format!("discarded text from {}", &rev[..12])),
        "{err}"
    );
    assert!(err.contains("verso show "), "{err}");
}

/// As above, when the failure comes while finishing the merge itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_after_head_moves_names_the_losing_revision() {
    let (_tmp, a, remote) = setup().await;
    let (ours, theirs) = ours_and_theirs(&a, &remote);
    // Reading the comments to re-anchor them fails.
    let _edit = ops::outside_edit::before_each_write(|store| {
        let comments = store.verso_dir().join("comments.jsonl");
        let _ = std::fs::remove_file(&comments);
        std::fs::create_dir(&comments).unwrap();
    });

    let id = register(&a);
    let err = Syncer::default()
        .sync(&id, &a, SyncRequest::default())
        .await
        .unwrap_err();
    let err = format!("{err:#}");
    assert_ne!(
        a.read_head().unwrap().unwrap(),
        ours,
        "HEAD should have moved: {err}"
    );
    let rev = losing(&a, [&ours, &theirs]);
    assert_eq!(err.matches("discarded text from").count(), 1, "{err}");
    assert!(
        err.contains(&format!("discarded text from {}", &rev[..12])),
        "{err}"
    );
}

/// When HEAD can't be moved after the file was replaced, the error says that
/// the file has the merged text, and which text that left out.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_head_write_names_the_losing_revision() {
    let (_tmp, a, remote) = setup().await;
    let (ours, theirs) = ours_and_theirs(&a, &remote);
    let pulled = cli::fetch_pull(&a, "origin", None, &AssetsMode::All)
        .await
        .unwrap();
    // A file can't be renamed over a directory.
    let _edit = ops::outside_edit::before_each_write(|store| {
        let head = store.verso_dir().join("HEAD");
        std::fs::remove_file(&head).unwrap();
        std::fs::create_dir(&head).unwrap();
    });

    let err = format!("{:#}", apply(&a, &pulled, None).unwrap_err());
    assert!(err.starts_with("failed to write HEAD"), "{err}");
    assert!(err.contains("uncommitted edits"), "{err}");
    let rev = losing(&a, [&ours, &theirs]);
    let named = format!("discarded text from {}", &rev[..12]);
    assert_eq!(err.matches(&named).count(), 1, "{err}");
}

/// A commit lands between the fetch and the decision: the sync must merge
/// with it, not fast-forward over it.
#[tokio::test(flavor = "multi_thread")]
async fn commit_between_fetch_and_write_is_merged_not_lost() {
    let (_tmp, a, remote) = setup().await;
    let r2 = push_from_elsewhere(&remote, &BASE.replace("Third.", "3rd."));
    let pulled = cli::fetch_pull(&a, "origin", None, &AssetsMode::All)
        .await
        .unwrap();

    let l2 = commit(&a, &contributor("Ann"), &BASE.replace("First", "1st"));
    let applied = apply(&a, &pulled, None).unwrap();

    assert_eq!(applied.report.state, SyncState::Synced);
    assert_eq!(applied.report.change, HeadChange::Merge);
    assert!(applied.push);
    let head = a.read_head().unwrap().unwrap();
    let mut parents = vec![l2, r2];
    parents.sort();
    assert_eq!(a.read_revision(&head).unwrap().parents, parents);
    let text = a.read_working_copy().unwrap();
    assert!(text.contains("1st") && text.contains("3rd."), "{text}");
}

/// The file is edited between the fetch and the decision: the sync must see
/// a dirty copy and leave it.
#[tokio::test(flavor = "multi_thread")]
async fn edit_between_fetch_and_write_is_kept() {
    let (_tmp, a, remote) = setup().await;
    push_from_elsewhere(&remote, &BASE.replace("Third.", "3rd."));
    let pulled = cli::fetch_pull(&a, "origin", None, &AssetsMode::All)
        .await
        .unwrap();

    let edited = format!("{BASE}\nTyped meanwhile.\n");
    std::fs::write(a.working_copy_path(), &edited).unwrap();
    let before = snapshot(&a);
    let applied = apply(&a, &pulled, None).unwrap();

    assert_eq!(applied.report.state, SyncState::RemoteAhead);
    assert!(!applied.push);
    assert_eq!(snapshot(&a), before);
}

/// Another program saves the file after the sync read it, before the rename:
/// the file keeps that text and HEAD stays put.
#[tokio::test(flavor = "multi_thread")]
async fn edit_during_the_write_is_kept() {
    let (_tmp, a, remote) = setup().await;
    push_from_elsewhere(&remote, &BASE.replace("Third.", "3rd."));
    let pulled = cli::fetch_pull(&a, "origin", None, &AssetsMode::All)
        .await
        .unwrap();
    let head = a.read_head().unwrap();

    let edited = format!("{BASE}\nSaved by an editor.\n");
    let _edit = ops::outside_edit::before_next_write(&edited);
    let applied = apply(&a, &pulled, None).unwrap();

    assert_eq!(applied.report.state, SyncState::RemoteAhead);
    assert_eq!(applied.report.change, HeadChange::Unchanged);
    assert_eq!(a.read_head().unwrap(), head);
    assert_eq!(a.read_working_copy().unwrap(), edited);
}

/// The same when merging: the merge revision may be stored, but HEAD doesn't
/// move to it.
#[tokio::test(flavor = "multi_thread")]
async fn edit_during_a_merge_write_is_kept() {
    let (_tmp, a, remote) = setup().await;
    push_from_elsewhere(&remote, &BASE.replace("Third.", "3rd."));
    let l2 = commit(&a, &contributor("Ann"), &BASE.replace("First", "1st"));
    let pulled = cli::fetch_pull(&a, "origin", None, &AssetsMode::All)
        .await
        .unwrap();

    let edited = "# Doc\n\nSaved by an editor.\n";
    let _edit = ops::outside_edit::before_next_write(edited);
    let applied = apply(&a, &pulled, None).unwrap();

    assert_eq!(applied.report.state, SyncState::RemoteAhead);
    assert!(!applied.push);
    assert_eq!(a.read_head().unwrap(), Some(l2));
    assert_eq!(a.read_working_copy().unwrap(), edited);
}

/// Ann's commit, and Bob's push that lands after her next sync fetched,
/// before its push.
fn lose_the_next_race(a: &Store, remote: &Remote) {
    commit(a, &contributor("Ann"), &BASE.replace("First", "1st"));
    remote.before_next_push(|server| {
        let head = server.read_head().unwrap().unwrap();
        let theirs = BASE.replace("Third.", "3rd.");
        let id = revision(server, &[&head], &contributor("Bob"), &theirs, Vec::new());
        server.write_head(&id).unwrap();
    });
}

/// Dan's comment and suggestion on HEAD.
fn review(store: &Store) {
    let dan = contributor("Dan");
    let head = store.read_head().unwrap().unwrap();
    store.append_contributor(&dan).unwrap();
    for record in [
        comment("c1c1c1c1c1c1c1c1", &head, &dan),
        suggestion("5a5a5a5a5a5a5a5a", &head, &dan),
    ] {
        store.append_comment(&to_storage_json(&record)).unwrap();
    }
}

/// Commit an image on top of HEAD.
fn commit_an_image(store: &Store) {
    std::fs::create_dir_all(store.root.join("assets")).unwrap();
    std::fs::write(store.root.join(PIC), b"new").unwrap();
    let text = store.read_working_copy().unwrap();
    let text = text.replace("# Doc\n", &format!("# Doc\n\n![p]({PIC})\n"));
    commit_with_assets(store, &contributor("Ann"), &text, vec![pic(store, b"new")]);
}

/// Check that the remote has `store`'s HEAD, with its images, and Dan's
/// [`review`].
fn assert_all_arrived(remote: &Remote, store: &Store) {
    let server = remote.store();
    let head = store.read_head().unwrap().unwrap();
    assert_eq!(remote.head(), head);
    for asset in server.read_revision(&head).unwrap().assets {
        assert!(server.asset_blob_exists(&asset.hash), "{}", asset.path);
    }
    assert_eq!(ids(&server), ["5a5a5a5a5a5a5a5a", "c1c1c1c1c1c1c1c1"]);
    let contributors = server.read_contributors().unwrap();
    assert!(contributors.contains(&contributor("Dan")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_that_loses_a_race_pulls_merges_and_retries() {
    // The code alone is enough, and so is the old text without a code.
    let coded = json!({ "message": "Too late", "extensions": { "code": "CONFLICT" } });
    for conflict in [Some(coded), None] {
        loses_a_race_and_retries(conflict).await;
    }
}

async fn loses_a_race_and_retries(conflict: Option<Value>) {
    let (_tmp, a, remote) = setup().await;
    remote.0.lock().unwrap().conflict = conflict;
    lose_the_next_race(&a, &remote);
    commit_an_image(&a);
    review(&a);

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Synced);
    assert_eq!(report.change, HeadChange::Merge);
    assert!(report.pushed);
    assert_eq!(remote.pushes(), 2);
    // Nothing of the refused push had arrived, so the second one has it all.
    assert_all_arrived(&remote, &a);
    let text = a.read_working_copy().unwrap();
    assert!(text.contains("1st") && text.contains("3rd."), "{text}");
}

/// Recovering from a rejected `verso push` by hand, as it says to: `verso
/// pull`, `verso merge` if that reports diverged histories, `verso push`.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_by_hand_after_a_conflict_sends_everything_again() {
    for diverged in [true, false] {
        let (_tmp, a, remote) = setup().await;
        let theirs = push_from_elsewhere(&remote, &BASE.replace("Third.", "3rd."));
        if diverged {
            commit_an_image(&a);
        }
        review(&a);

        let before = files(&remote.store());
        let err = cli::push_to_remote(&a, "origin").await.unwrap_err();
        assert!(err.is::<cli::NotFastForward>(), "{err:#}");
        assert!(files(&remote.store()) == before, "it changed the remote");

        match cli::pull_from_remote(&a, "origin").await.unwrap() {
            cli::PullOutcome::Diverged { remote, .. } if diverged => {
                let (file, source) = (a.working_copy_path(), cli::MergeSource::Revision(remote));
                cli::cmd_merge(file, source, Default::default(), true).unwrap();
            }
            cli::PullOutcome::FastForwarded { to, .. } if !diverged => assert_eq!(to, theirs),
            other => panic!("{other:?}"),
        }
        cli::push_to_remote(&a, "origin").await.unwrap();
        assert_all_arrived(&remote, &a);
    }
}

/// Whatever the remote refuses a push for, it checks before it stores any of
/// the push.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_refused_for_any_reason_changes_nothing_on_the_remote() {
    type Break = fn(&mut Value);
    let refusals: [(&str, Break); 10] = [
        ("not found", |p| p["newHead"] = "0".repeat(64).into()),
        ("bad content", |p| {
            p["objects"][0]["contentBlob"] = B64.encode("other").into();
        }),
        ("missing blob", |p| p["assetBlobs"] = json!([])),
        ("bad blob", |p| {
            p["assetBlobs"][0]["content"] = B64.encode("other").into();
        }),
        ("invalid contributor ID", |p| {
            p["contributors"][0]["id"] = "verso-merge".into();
        }),
        ("invalid agent", |p| {
            p["contributors"][0]["agent"] = "".into();
        }),
        ("unknown contributor", |p| {
            p["suggestions"][0]["contributor"] = "0123456789abcdef".into();
        }),
        ("unknown contributor null", |p| {
            p["comments"][0]["contributor"] = Value::Null;
        }),
        ("unknown contributor 7", |p| {
            p["suggestions"][0]["contributor"] = 7.into();
        }),
        ("both a comment and a suggestion", |p| {
            p["suggestions"][0]["id"] = p["comments"][0]["id"].clone();
        }),
    ];
    let (_tmp, a, remote) = setup().await;
    commit_an_image(&a);
    review(&a);
    remote.refuse_pushes(Some("not now"));
    cli::push_to_remote(&a, "origin").await.unwrap_err();
    let sent = remote.0.lock().unwrap().last_push.clone();

    let server = remote.store();
    let before = files(&server);
    for (why, break_it) in refusals {
        let mut broken = sent.clone();
        break_it(&mut broken);
        let err = format!("{:#}", push(&server, &broken).unwrap_err());
        assert!(err.contains(why), "{why}: {err}");
        assert!(files(&server) == before, "{why}: it changed the remote");
    }
    push(&server, &sent).unwrap();
    assert_all_arrived(&remote, &a);
}

/// Push as `verso push` does, or as a background sync does.
async fn push_from(store: &Store, by_hand: bool) -> Result<()> {
    if by_hand {
        cli::push_to_remote(store, "origin").await?;
    } else {
        sync_document(store, "origin", None).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_refused_for_any_reason_is_sent_again_in_full() {
    let coded = |code: &str| json!({ "message": "not now", "extensions": { "code": code } });
    let refusals = [
        coded("DOCUMENT_FULL"),
        coded("STORAGE_FULL"),
        coded("RATE_LIMITED"),
        coded("PUSH_TOO_LARGE"),
        coded("SOMETHING_NEW"),
        json!({ "message": "not now" }),
    ];
    for refusal in refusals {
        for by_hand in [true, false] {
            let (_tmp, a, remote) = setup().await;
            commit_an_image(&a);
            review(&a);
            remote.0.lock().unwrap().refusal = Some(refusal.clone());
            let err = format!("{:#}", push_from(&a, by_hand).await.unwrap_err());
            assert!(err.contains("not now"), "{refusal}: {err}");
            assert_eq!(remote.pushes(), 1, "{refusal}");

            remote.refuse_pushes(None);
            push_from(&a, by_hand).await.unwrap();
            assert_all_arrived(&remote, &a);
        }
    }
}

/// After an error that isn't a refusal, the push may have been stored or not
/// (protocol §3.2). The next one looks at the remote again, and works for both.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_that_may_have_been_stored_is_followed_by_one_that_works() {
    for failure in [Failure::Stored, Failure::NotStored] {
        for by_hand in [true, false] {
            let (_tmp, a, remote) = setup().await;
            commit_an_image(&a);
            review(&a);
            let local = files(&a);
            remote.fail_next_push(failure);
            let err = format!("{:#}", push_from(&a, by_hand).await.unwrap_err());
            assert!(err.contains("internal error"), "{err}");

            let stored = files(&remote.store());
            push_from(&a, by_hand).await.unwrap();
            assert_all_arrived(&remote, &a);
            assert!(files(&a) == local, "{failure:?}: it changed the replica");
            if failure == Failure::Stored {
                assert!(files(&remote.store()) == stored, "it was stored twice");
                // A sync compares the comments too, so it sends nothing.
                assert_eq!(remote.pushes(), if by_hand { 2 } else { 1 });
            }
        }
    }
}

/// The answer to a push has to have the head that was sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_answered_with_another_head_fails() {
    let other = "0".repeat(64);
    for wrong in [json!(other), json!(""), Value::Null] {
        for by_hand in [true, false] {
            let (_tmp, a, remote) = setup().await;
            commit_an_image(&a);
            review(&a);
            let sent = a.read_head().unwrap().unwrap();
            remote.0.lock().unwrap().wrong_head = Some(wrong.clone());

            let err = push_from(&a, by_hand).await.unwrap_err();
            assert_eq!(is_push_failure(&err), !by_hand, "{err:#}");
            let err = format!("{err:#}");
            let returned = match wrong == other.as_str() {
                true => format!("returned head {other} instead of {sent}"),
                false => format!("returned no head instead of {sent}"),
            };
            assert!(err.contains(&returned), "{err}");
            assert!(err.contains("run `verso pull "), "{err}");
            assert_eq!(remote.pushes(), 1);

            // This server had stored it.
            remote.0.lock().unwrap().wrong_head = None;
            push_from(&a, by_hand).await.unwrap();
            assert_all_arrived(&remote, &a);
        }
    }
}

/// As above, but someone builds on the stored push before the next sync, which
/// must not take the remote's head for a rival of the local one.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_push_that_others_built_on_is_fast_forwarded() {
    let (_tmp, a, remote) = setup().await;
    let ours = BASE.replace("First", "1st");
    commit(&a, &contributor("Ann"), &ours);
    review(&a);
    remote.fail_next_push(Failure::Stored);
    sync_document(&a, "origin", None).await.unwrap_err();
    let theirs = push_from_elsewhere(&remote, &ours.replace("Third.", "3rd."));

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Synced);
    assert_eq!(report.change, HeadChange::FastForward);
    assert_eq!(a.read_head().unwrap(), Some(theirs));
    assert_eq!(remote.pushes(), 1);
    assert_all_arrived(&remote, &a);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_with_another_code_is_not_retried_as_a_conflict() {
    let (_tmp, a, remote) = setup().await;
    let message = "not a fast-forward: quoted by another error";
    remote.0.lock().unwrap().conflict =
        Some(json!({ "message": message, "extensions": { "code": "SOMETHING_NEW" } }));
    lose_the_next_race(&a, &remote);

    let err = sync_document(&a, "origin", None).await.unwrap_err();
    assert!(is_push_failure(&err), "{err:#}");
    assert_eq!(remote.pushes(), 1);
}

/// `--` keeps clap from reading a file named `-draft.md` as an option.
#[test]
fn the_merge_command_guards_a_file_that_looks_like_an_option() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::init(tmp.path(), "-draft").unwrap();
    assert_eq!(
        merge_command(&store, &["merge"], "0123456789abcdef"),
        "verso merge -- -draft.md 0123456789ab"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merge_is_announced_before_a_push_that_fails() {
    let (_tmp, a, remote) = setup().await;
    push_from_elsewhere(&remote, &BASE.replace("Second line.", "Theirs."));
    commit(
        &a,
        &contributor("Ann"),
        &BASE.replace("Second line.", "Ours."),
    );
    remote.before_next_push(|server| std::fs::remove_dir_all(server.verso_dir()).unwrap());

    let mut reports = Vec::new();
    let options = SyncOptions::default();
    let err = sync_document_with(&a, "origin", options, |r| reports.push(r.clone()))
        .await
        .unwrap_err();
    assert!(is_push_failure(&err), "{err:#}");
    assert!(format!("{err:#}").starts_with("push failed: "), "{err:#}");
    let [report] = &reports[..] else {
        panic!("{reports:?}");
    };
    assert_eq!(report.change, HeadChange::Merge);
    assert_eq!(report.lww_count(), 1);
    assert_eq!(report.head, a.read_head().unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merge_keeps_tracked_images_and_adds_the_remotes() {
    let tmp = tempfile::tempdir().unwrap();
    let a = replica(tmp.path(), "a");
    let ann = contributor("Ann");
    let text = format!("{BASE}\n![p]({PIC})\n");
    std::fs::create_dir_all(a.root.join("assets")).unwrap();
    std::fs::write(a.root.join(PIC), b"base").unwrap();
    let base = pic(&a, b"base");
    commit_with_assets(&a, &ann, &text, vec![base.clone()]);
    let server = clone(&a, tmp.path(), "server");
    pic(&server, b"base");
    let remote = serve_remote(server, &[&a]).await;
    let ours = text.replace("First", "1st");
    commit_with_assets(&a, &ann, &ours, vec![base.clone()]);
    let server = remote.store();
    let added = AssetEntry {
        path: "assets/q.png".to_string(),
        ..pic(&server, b"added")
    };
    let theirs = format!("{text}\n![q](assets/q.png)\n");
    let assets = vec![base.clone(), added.clone()];
    let id = revision(
        &server,
        &[&remote.head()],
        &contributor("Bob"),
        &theirs,
        assets.clone(),
    );
    server.write_head(&id).unwrap();

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.change, HeadChange::Merge);
    let merged = a.read_revision(&report.head.unwrap()).unwrap();
    assert_eq!(merged.assets, assets);
    assert_eq!(std::fs::read(a.root.join(PIC)).unwrap(), b"base");
    assert_eq!(
        std::fs::read(a.root.join("assets/q.png")).unwrap(),
        b"added"
    );
}

/// Give `to` the remotes of `from`.
pub(crate) fn same_remotes(from: &Store, to: &Store) {
    let mut config = to.read_config().unwrap();
    config.remotes = from.read_config().unwrap().remotes;
    to.write_config(&config).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_empty_replica_fast_forwards() {
    let (tmp, a, _remote) = setup().await;
    let fresh = replica(tmp.path(), "fresh");
    same_remotes(&a, &fresh);

    let report = sync_document(&fresh, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Synced);
    assert_eq!(report.change, HeadChange::FastForward);
    assert_eq!(fresh.read_head().unwrap(), a.read_head().unwrap());
    assert_eq!(fresh.read_working_copy().unwrap(), BASE);
}

#[tokio::test(flavor = "multi_thread")]
async fn text_in_a_replica_with_no_revisions_is_kept() {
    let (tmp, a, _remote) = setup().await;
    let fresh = replica(tmp.path(), "fresh");
    same_remotes(&a, &fresh);
    std::fs::write(fresh.working_copy_path(), "# Mine\n").unwrap();
    let before = snapshot(&fresh);

    let report = sync_document(&fresh, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::RemoteAhead);
    assert_eq!(snapshot(&fresh), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_file_is_not_recreated() {
    let (_tmp, a, remote) = setup().await;
    push_from_elsewhere(&remote, &BASE.replace("Third.", "3rd."));
    let head = a.read_head().unwrap();
    std::fs::remove_file(a.working_copy_path()).unwrap();

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::RemoteAhead);
    assert!(report.message.unwrap().contains("missing"));
    assert!(!a.working_copy_path().exists());
    assert_eq!(a.read_head().unwrap(), head);
}

/// The sync waits, as for a missing file, and doesn't write through the link.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_document_link_to_another_file_holds_the_sync() {
    let (tmp, a, remote) = setup().await;
    push_from_elsewhere(&remote, &BASE.replace("Third.", "3rd."));
    let head = a.read_head().unwrap().unwrap();
    let other = tmp.path().join("profile");
    std::fs::remove_file(a.working_copy_path()).unwrap();
    std::os::unix::fs::symlink(&other, a.working_copy_path()).unwrap();

    for (has_head, text) in [(true, None), (false, Some("")), (false, Some("mine"))] {
        if let Some(text) = text {
            std::fs::write(&other, text).unwrap();
        }
        let head = if has_head { &head } else { "null" };
        std::fs::write(a.verso_dir().join("HEAD"), head).unwrap();
        let report = sync_document(&a, "origin", None).await.unwrap();
        assert_eq!(report.state, SyncState::RemoteAhead);
        let message = report.message.unwrap();
        assert!(message.contains("is a symbolic link to"), "{message}");
        // `verso serve` shows this to anyone who can reach it.
        assert!(!message.contains('/') && !message.contains("profile"));
        assert_eq!(std::fs::read_to_string(&other).ok().as_deref(), text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_with_no_revisions_is_pushed_to() {
    let tmp = tempfile::tempdir().unwrap();
    let a = replica(tmp.path(), "a");
    let head = commit(&a, &contributor("Ann"), BASE);
    let remote = serve_remote(replica(tmp.path(), "server"), &[&a]).await;

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Synced);
    assert!(report.pushed);
    assert_eq!(report.remote_head.as_deref(), Some(head.as_str()));
    assert_eq!(remote.head(), head);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_last_sync_is_kept() {
    let (_tmp, a, _remote) = setup().await;
    let id = register(&a);
    let syncer = Syncer::default();
    assert!(syncer.last(&id).is_none());
    syncer.sync(&id, &a, SyncRequest::default()).await.unwrap();
    assert_eq!(syncer.last(&id).unwrap().report.state, SyncState::Synced);
}

#[tokio::test(flavor = "multi_thread")]
async fn document_arrives_with_assets_contributors_comments_and_suggestions() {
    let (tmp, a, remote) = setup().await;
    let b = clone(&a, tmp.path(), "b");
    same_remotes(&a, &b);

    // Cat adds an image, a comment and a suggestion on replica a.
    let cat = contributor("Cat");
    let image = b"\x89PNG not really".to_vec();
    let (hash, size) = compute_asset_hash(&image);
    a.store_asset_blob(&hash, &image).unwrap();
    std::fs::create_dir_all(a.root.join("assets")).unwrap();
    std::fs::write(a.root.join("assets/pic.png"), &image).unwrap();
    let text = format!("{BASE}\n![pic](assets/pic.png)\n");
    let entry = AssetEntry {
        path: "assets/pic.png".to_string(),
        hash: hash.clone(),
        size,
    };
    let l2 = commit_with_assets(&a, &cat, &text, vec![entry]);
    a.append_comment(&to_storage_json(&comment("c1c1c1c1c1c1c1c1", &l2, &cat)))
        .unwrap();
    a.append_comment(&to_storage_json(&suggestion("5a5a5a5a5a5a5a5a", &l2, &cat)))
        .unwrap();

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert!(report.pushed);
    assert_eq!(remote.head(), l2);

    let report = sync_document(&b, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Synced);
    assert_eq!(report.change, HeadChange::FastForward);
    assert_eq!(b.read_head().unwrap().as_deref(), Some(l2.as_str()));
    assert_eq!(b.read_working_copy().unwrap(), canon::canonicalize(&text));
    assert_eq!(b.read_asset_blob(&hash).unwrap(), image);
    assert_eq!(std::fs::read(b.root.join("assets/pic.png")).unwrap(), image);
    assert!(b
        .read_contributors()
        .unwrap()
        .iter()
        .any(|c| c.id == cat.id));
    assert_eq!(ids(&b), ["5a5a5a5a5a5a5a5a", "c1c1c1c1c1c1c1c1"]);
    for record in b.read_comments().unwrap() {
        assert_eq!(record["anchor"]["rev"], l2.as_str(), "{record}");
    }

    // Nothing is left to send either way.
    let pushes = remote.pushes();
    assert!(!sync_document(&a, "origin", None).await.unwrap().pushed);
    assert!(!sync_document(&b, "origin", None).await.unwrap().pushed);
    assert_eq!(remote.pushes(), pushes);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resolved_comment_is_pushed() {
    let (_tmp, a, remote) = setup().await;
    let head = a.read_head().unwrap().unwrap();
    let ann = contributor("Ann");
    let mut record = comment("c1c1c1c1c1c1c1c1", &head, &ann);
    a.append_comment(&to_storage_json(&record)).unwrap();
    sync_document(&a, "origin", None).await.unwrap();

    record["status"] = "resolved".into();
    record["last_modified"] = "2026-02-01T00:00:00.000Z".into();
    a.append_comment(&to_storage_json(&record)).unwrap();
    let report = sync_document(&a, "origin", None).await.unwrap();
    assert!(report.pushed);
    let server = remote.store().read_comments().unwrap();
    assert_eq!(server[0]["status"], "resolved");
}

/// Who reviewed a suggestion, and why, reaches a replica that already has it.
#[tokio::test(flavor = "multi_thread")]
async fn a_reviewed_suggestion_reaches_the_other_replica() {
    let (tmp, a, remote) = setup().await;
    let b = clone(&a, tmp.path(), "b");
    same_remotes(&a, &b);
    let head = a.read_head().unwrap().unwrap();
    // A legacy record, without the review fields.
    let mut record = suggestion("5a5a5a5a5a5a5a5a", &head, &contributor("Ann"));
    a.append_comment(&to_storage_json(&record)).unwrap();
    sync_document(&a, "origin", None).await.unwrap();
    sync_document(&b, "origin", None).await.unwrap();
    assert_eq!(b.read_comments().unwrap()[0]["status"], "pending");

    record["status"] = "rejected".into();
    record["last_modified"] = "2026-02-01T00:00:00.000Z".into();
    record["accepted_by"] = "a1".into();
    record["rejected_by"] = "b2".into();
    record["rejection_reason"] = "off topic".into();
    a.append_comment(&to_storage_json(&record)).unwrap();
    assert!(sync_document(&a, "origin", None).await.unwrap().pushed);
    sync_document(&b, "origin", None).await.unwrap();
    for store in [&remote.store(), &b] {
        let got = &store.read_comments().unwrap()[0];
        assert_eq!(got["accepted_by"], "a1");
        assert_eq!(got["rejected_by"], "b2");
        assert_eq!(got["rejection_reason"], "off topic");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn syncer_needs_a_remote() {
    let tmp = tempfile::tempdir().unwrap();
    let a = replica(tmp.path(), "a");
    commit(&a, &contributor("Ann"), BASE);
    let id = register(&a);
    let err = Syncer::default()
        .sync(&id, &a, SyncRequest::default())
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("no remote"), "{err:#}");
}

// ---------------------------------------------------------------------------
// Asset conflicts and contributor renames
// ---------------------------------------------------------------------------

pub(crate) const PIC: &str = "assets/p.png";

/// Store `bytes` as the blob of `PIC` in `store`, and return its entry.
fn pic(store: &Store, bytes: &[u8]) -> AssetEntry {
    let (hash, size) = compute_asset_hash(bytes);
    store.store_asset_blob(&hash, bytes).unwrap();
    AssetEntry {
        path: PIC.to_string(),
        hash,
        size,
    }
}

/// A replica and remote whose history has `PIC`, then a local commit and a
/// later remote one that each change its bytes, and nothing else.
pub(crate) async fn both_change_the_image() -> (tempfile::TempDir, Store, Remote) {
    let tmp = tempfile::tempdir().unwrap();
    let a = replica(tmp.path(), "a");
    let text = format!("{BASE}\n![p]({PIC})\n");
    let ann = contributor("Ann");
    std::fs::create_dir_all(a.root.join("assets")).unwrap();
    std::fs::write(a.root.join(PIC), b"base").unwrap();
    let base = pic(&a, b"base");
    commit_with_assets(&a, &ann, &text, vec![base]);
    let server = clone(&a, tmp.path(), "server");
    pic(&server, b"base");
    let remote = serve_remote(server, &[&a]).await;

    std::fs::write(a.root.join(PIC), b"ours").unwrap();
    let ours = pic(&a, b"ours");
    commit_with_assets(&a, &ann, &text, vec![ours]);
    std::thread::sleep(std::time::Duration::from_millis(5));
    let server = remote.store();
    let theirs = pic(&server, b"theirs");
    let head = remote.head();
    let id = revision(&server, &[&head], &contributor("Bob"), &text, vec![theirs]);
    server.write_head(&id).unwrap();
    (tmp, a, remote)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_image_both_sides_changed_is_a_conflict_without_auto_resolve() {
    let (_tmp, a, remote) = both_change_the_image().await;
    set_auto_resolve(&a, false);
    let before = snapshot(&a);

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Conflict);
    assert!(report.message.unwrap().contains("1 asset file(s)"));
    assert_eq!(snapshot(&a), before);
    assert_eq!(std::fs::read(a.root.join(PIC)).unwrap(), b"ours");
    assert_eq!(remote.pushes(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_image_both_sides_changed_is_reported_with_auto_resolve() {
    let (_tmp, a, _remote) = both_change_the_image().await;

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Synced);
    assert_eq!(report.change, HeadChange::Merge);
    assert_eq!(report.lww_count(), 0);
    assert_eq!(report.asset_conflict_count, 1);
    assert!(report.pushed);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rename_of_this_replicas_author_is_pushed() {
    let (_tmp, a, remote) = setup().await;
    let renamed = Contributor {
        name: "Ann Smith".to_string(),
        ..contributor("Ann")
    };
    let mut config = a.read_config().unwrap();
    config.author = Some(verso_core::store::AuthorConfig {
        name: renamed.name.clone(),
        email: renamed.email.clone(),
    });
    a.write_config(&config).unwrap();
    a.append_contributor(&renamed).unwrap();

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert!(report.pushed);
    let name = |store: &Store| {
        let all = store.read_contributors().unwrap();
        all.into_iter().find(|c| c.id == renamed.id).unwrap().name
    };
    assert_eq!(name(&a), "Ann Smith");
    assert_eq!(name(&remote.store()), "Ann Smith");
    assert!(!sync_document(&a, "origin", None).await.unwrap().pushed);
}

/// Write `[author]` to `store`'s config as a user or an older version would,
/// with a `contributor_id` if there is one.
fn write_author(store: &Store, name: &str, email: &str, saved_id: Option<&str>) {
    let path = store.verso_dir().join("config.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    let mut text = text.split("\n[author]").next().unwrap().to_string();
    text += &format!("\n[author]\nname = {name:?}\nemail = {email:?}\n");
    if let Some(id) = saved_id {
        text += &format!("contributor_id = {id:?}\n");
    }
    std::fs::write(path, text).unwrap();
}

/// Someone who changes their email is a second contributor. The first one's
/// record isn't changed, here or in another replica, and both replicas settle
/// though one still has the `contributor_id` that older versions saved.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_email_leaves_the_old_contributor_alone() {
    let (tmp, a, remote) = setup().await;
    let b = clone(&a, tmp.path(), "b");
    same_remotes(&a, &b);
    let old = contributor("Ann");
    let new = Contributor {
        name: "Ann".to_string(),
        ..contributor("Ann.Smith")
    };
    write_author(&a, "Ann", &new.email, Some(&old.id));
    write_author(&b, "Ann", &new.email, None);
    let record = |store: &Store, id: &str| {
        let all = store.read_contributors().unwrap();
        all.into_iter().find(|c| c.id == id)
    };

    // Before anything is written with the new email.
    assert!(!sync_document(&a, "origin", None).await.unwrap().pushed);
    assert_eq!(record(&a, &old.id).as_ref(), Some(&old));
    assert_eq!(record(&remote.store(), &old.id).as_ref(), Some(&old));

    for (store, more) in [(&a, "From a"), (&b, "From b")] {
        let text = store.read_working_copy().unwrap() + &format!("\n{more}.\n");
        std::fs::write(store.working_copy_path(), text).unwrap();
        ops::commit(store, None, ops::Agent(None)).unwrap();
        let head = store.read_head().unwrap().unwrap();
        assert_eq!(store.read_revision(&head).unwrap().contributor, new.id);
        assert!(sync_document(store, "origin", None).await.unwrap().pushed);
    }
    sync_document(&a, "origin", None).await.unwrap();
    for store in [&a, &b, &a, &b] {
        assert!(!sync_document(store, "origin", None).await.unwrap().pushed);
    }
    for store in [&a, &b, &remote.store()] {
        assert_eq!(record(store, &old.id).as_ref(), Some(&old));
        assert_eq!(record(store, &new.id).as_ref(), Some(&new));
    }
}

/// An `[author]` with a blank email is nobody's, so there is no record to
/// protect from the remote's.
#[tokio::test(flavor = "multi_thread")]
async fn an_author_with_a_blank_email_is_no_author() {
    let (_tmp, a, _remote) = setup().await;
    let ann = contributor("Ann");
    write_author(&a, "Someone", " ", Some(&ann.id));
    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!((report.author, report.pushed), (None, false));
    assert!(a.read_contributors().unwrap().contains(&ann));
}

/// A record for a reserved identity is never sent, as the server would refuse
/// the push, and doesn't count as something to push.
#[tokio::test(flavor = "multi_thread")]
async fn a_reserved_contributor_is_not_pushed() {
    let (_tmp, a, remote) = setup().await;
    a.append_contributor(&Contributor {
        id: "anonymous".to_string(),
        ..contributor("Anonymous")
    })
    .unwrap();
    assert!(!sync_document(&a, "origin", None).await.unwrap().pushed);

    commit(&a, &contributor("Ann"), "# Changed\n");
    assert!(sync_document(&a, "origin", None).await.unwrap().pushed);
    let known = remote.store().read_contributors().unwrap();
    assert!(known.iter().all(|c| c.id != "anonymous"));
}

/// A malformed `agent` is left out of what is sent, as the server may refuse
/// the push for it, and doesn't count as something to push.
#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_agent_is_not_pushed() {
    let bob = Contributor {
        agent: Some(" claude".to_string()),
        ..contributor("Bob")
    };
    // Only here: the record is pushed without it.
    let (_tmp, a, remote) = setup().await;
    a.append_contributor(&bob).unwrap();
    assert!(sync_document(&a, "origin", None).await.unwrap().pushed);
    let known = remote.store().read_contributors().unwrap();
    assert!(known.contains(&contributor("Bob")), "{known:?}");
    assert!(!sync_document(&a, "origin", None).await.unwrap().pushed);

    // From a server that stored one: there is nothing to push back.
    let (_tmp, a, remote) = setup().await;
    remote.store().append_contributor(&bob).unwrap();
    for _ in 0..2 {
        assert!(!sync_document(&a, "origin", None).await.unwrap().pushed);
    }
}

/// An `agent` only one side has reaches the other, whichever side that is,
/// and whether or not the record is this replica's own author.
#[tokio::test(flavor = "multi_thread")]
async fn agent_survives_sync_in_either_direction() {
    for own in [false, true] {
        for local_has_it in [false, true] {
            let (_tmp, a, remote) = setup().await;
            let without = Contributor {
                id: "ff8d9819fc0e12bf".to_string(),
                name: "Alice".to_string(),
                email: "alice@example.com".to_string(),
                agent: None,
            };
            let with = Contributor {
                agent: Some("claude".to_string()),
                ..without.clone()
            };
            if own {
                let mut config = a.read_config().unwrap();
                config.author = Some(verso_core::store::AuthorConfig {
                    name: without.name.clone(),
                    email: without.email.clone(),
                });
                a.write_config(&config).unwrap();
            }
            let (local, theirs) = if local_has_it {
                (&with, &without)
            } else {
                (&without, &with)
            };
            a.append_contributor(local).unwrap();
            remote.store().append_contributor(theirs).unwrap();

            let report = sync_document(&a, "origin", None).await.unwrap();
            assert_eq!(report.pushed, local_has_it);
            for store in [&a, &remote.store()] {
                assert!(store.read_contributors().unwrap().contains(&with));
            }
            assert!(!sync_document(&a, "origin", None).await.unwrap().pushed);
        }
    }
}

/// Two replicas of one author that spell the agent differently settle on the
/// remote's spelling instead of pushing over each other. A local rename is
/// still pushed.
#[tokio::test(flavor = "multi_thread")]
async fn agent_spelling_of_own_author_settles_on_the_remotes() {
    let (_tmp, a, remote) = setup().await;
    let record = |name: &str, agent: &str| Contributor {
        id: "ff8d9819fc0e12bf".to_string(),
        name: name.to_string(),
        email: "alice@example.com".to_string(),
        agent: Some(agent.to_string()),
    };
    let mut config = a.read_config().unwrap();
    config.author = Some(verso_core::store::AuthorConfig {
        name: "Alice".to_string(),
        email: "alice@example.com".to_string(),
    });
    a.write_config(&config).unwrap();
    a.append_contributor(&record("Alice", "Claude")).unwrap();
    let theirs = record("Alice", "claude");
    remote.store().append_contributor(&theirs).unwrap();

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert!(!report.pushed);
    assert!(a.read_contributors().unwrap().contains(&theirs));

    let renamed = record("Alice L.", "claude");
    config.author.as_mut().unwrap().name = renamed.name.clone();
    a.write_config(&config).unwrap();
    a.append_contributor(&renamed).unwrap();
    assert!(sync_document(&a, "origin", None).await.unwrap().pushed);
    for store in [&a, &remote.store()] {
        assert!(store.read_contributors().unwrap().contains(&renamed));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn another_contributors_rename_arrives() {
    let (_tmp, a, remote) = setup().await;
    let renamed = Contributor {
        name: "Ann Smith".to_string(),
        ..contributor("Ann")
    };
    // Ann renamed herself elsewhere; this replica's author is someone else.
    remote.store().append_contributor(&renamed).unwrap();
    let mut config = a.read_config().unwrap();
    let bob = contributor("Bob");
    config.author = Some(verso_core::store::AuthorConfig {
        name: bob.name,
        email: bob.email,
    });
    a.write_config(&config).unwrap();

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert!(!report.pushed);
    let all = a.read_contributors().unwrap();
    assert_eq!(
        all.iter().find(|c| c.id == renamed.id).unwrap().name,
        "Ann Smith"
    );
}

// ---------------------------------------------------------------------------
// Asset files on disk, files with no revisions, and a remote that changes
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn an_uncommitted_image_change_holds_the_remote_back() {
    let (_tmp, a, remote) = both_change_the_image().await;
    // Undo the local commit's image change on disk: HEAD records "ours",
    // the file holds something else.
    std::fs::write(a.root.join(PIC), b"edited, not committed").unwrap();
    let before = snapshot(&a);

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::RemoteAhead);
    assert!(report.message.unwrap().contains(PIC));
    assert_eq!(snapshot(&a), before);
    assert_eq!(
        std::fs::read(a.root.join(PIC)).unwrap(),
        b"edited, not committed"
    );
    assert_eq!(remote.pushes(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_image_saved_during_its_replacement_is_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let a = replica(tmp.path(), "a");
    let text = format!("{BASE}\n![p]({PIC})\n");
    std::fs::create_dir_all(a.root.join("assets")).unwrap();
    std::fs::write(a.root.join(PIC), b"base").unwrap();
    let base = pic(&a, b"base");
    commit_with_assets(&a, &contributor("Ann"), &text, vec![base]);
    let server = clone(&a, tmp.path(), "server");
    pic(&server, b"base");
    let remote = serve_remote(server, &[&a]).await;
    let server = remote.store();
    let theirs = pic(&server, b"theirs");
    let head = remote.head();
    let r2 = revision(&server, &[&head], &contributor("Bob"), &text, vec![theirs]);
    server.write_head(&r2).unwrap();
    let pulled = cli::fetch_pull(&a, "origin", None, &AssetsMode::All)
        .await
        .unwrap();

    // The second write is the image's: an editor saves it just before.
    let mut writes = 0;
    let _edit = ops::outside_edit::before_each_write(move |store| {
        writes += 1;
        if writes == 2 {
            std::fs::write(store.root.join(PIC), b"saved by an editor").unwrap();
        }
    });
    let applied = apply(&a, &pulled, None).unwrap();
    assert_eq!(applied.report.change, HeadChange::FastForward);
    assert_eq!(
        std::fs::read(a.root.join(PIC)).unwrap(),
        b"saved by an editor"
    );
    let stray = std::fs::read_dir(a.root.join("assets")).unwrap().count();
    assert_eq!(stray, 1, "the temporary file is removed");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_image_write_is_reported_and_retried() {
    use std::os::unix::fs::PermissionsExt;
    let (tmp, a, remote) = setup().await;
    let _ = tmp;
    let server = remote.store();
    let text = format!("{BASE}\n![p]({PIC})\n");
    let theirs = pic(&server, b"theirs");
    // A path that no file can have, which isn't tried again.
    let impossible = AssetEntry {
        path: "doc.md/x.png".to_string(),
        ..theirs.clone()
    };
    let assets = vec![theirs, impossible];
    let head = remote.head();
    let r2 = revision(&server, &[&head], &contributor("Bob"), &text, assets);
    server.write_head(&r2).unwrap();
    let dir = a.root.join("assets");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    let id = register(&a);
    let syncer = Syncer::default();
    let last = syncer.sync(&id, &a, SyncRequest::default()).await.unwrap();
    assert_eq!(last.report.change, HeadChange::FastForward);
    assert!(last.report.asset_restore_error.is_some());
    assert!(!a.root.join(PIC).exists());

    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let last = syncer.sync(&id, &a, SyncRequest::default()).await.unwrap();
    assert_eq!(last.report.change, HeadChange::Unchanged);
    assert_eq!(last.report.asset_restore_error, None);
    assert!(last.report.asset_retry.is_none());
    assert_eq!(std::fs::read(a.root.join(PIC)).unwrap(), b"theirs");
}

/// An image that couldn't be replaced holds its old bytes, which must not
/// pass for an edit: not in the retry, nor when more revisions arrive.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_image_replacement_is_retried() {
    let tmp = tempfile::tempdir().unwrap();
    let a = replica(tmp.path(), "a");
    let text = format!("{BASE}\n![p]({PIC})\n");
    std::fs::create_dir_all(a.root.join("assets")).unwrap();
    std::fs::write(a.root.join(PIC), b"base").unwrap();
    let base = pic(&a, b"base");
    commit_with_assets(&a, &contributor("Ann"), &text, vec![base]);
    let server = clone(&a, tmp.path(), "server");
    pic(&server, b"base");
    let remote = serve_remote(server, &[&a]).await;
    let server = remote.store();
    let push = |text: &str| {
        let assets = vec![pic(&server, b"theirs")];
        let id = revision(
            &server,
            &[&remote.head()],
            &contributor("Bob"),
            text,
            assets,
        );
        server.write_head(&id).unwrap();
        id
    };
    let r2 = push(&text);
    // Something in the way of the temporary file.
    let temp = format!("assets/.verso-restore-{}.tmp", std::process::id());
    let in_the_way = a.root.join(temp);
    std::fs::create_dir(&in_the_way).unwrap();

    let id = register(&a);
    let syncer = Syncer::default();
    let last = syncer.sync(&id, &a, SyncRequest::default()).await.unwrap();
    assert_eq!(last.report.change, HeadChange::FastForward);
    assert!(last.report.asset_restore_error.is_some());
    let r3 = push(&text.replace("Third.", "3rd."));
    let last = syncer.sync(&id, &a, SyncRequest::default()).await.unwrap();
    assert!(last.report.asset_restore_error.is_some());
    assert_eq!(a.read_head().unwrap().unwrap(), r2);
    assert_eq!(std::fs::read(a.root.join(PIC)).unwrap(), b"base");

    std::fs::remove_dir(&in_the_way).unwrap();
    let last = syncer.sync(&id, &a, SyncRequest::default()).await.unwrap();
    assert!(last.report.asset_restore_error.is_none());
    assert_eq!(std::fs::read(a.root.join(PIC)).unwrap(), b"theirs");
    assert_eq!(a.read_head().unwrap().unwrap(), r3);
}

/// Status names a file that verso didn't update, but that doesn't hold back a sync.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_was_not_updated_holds_back_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let a = replica(tmp.path(), "a");
    let text = format!("{BASE}\n![p](assets/p.pdf)\n");
    let pdf = |store: &Store, data: &[u8]| AssetEntry {
        path: "assets/p.pdf".to_string(),
        ..pic(store, data)
    };
    std::fs::create_dir_all(a.root.join("assets")).unwrap();
    std::fs::write(a.root.join("assets/p.pdf"), b"v1").unwrap();
    let v1 = pdf(&a, b"v1");
    commit_with_assets(&a, &contributor("Ann"), &text, vec![v1]);
    let remote = serve_remote(clone(&a, tmp.path(), "server"), &[&a]).await;
    let server = remote.store();
    let id = register(&a);
    let syncer = Syncer::default();
    for data in [b"v2", b"v3"] {
        let assets = vec![pdf(&server, data)];
        let parent = remote.head();
        let head = revision(&server, &[&parent], &contributor("Bob"), &text, assets);
        server.write_head(&head).unwrap();
        let last = syncer.sync(&id, &a, SyncRequest::default()).await.unwrap();
        assert_eq!(last.report.state, SyncState::Synced);
        assert_eq!(a.read_head().unwrap().unwrap(), head);
        let assets = a.read_revision(&head).unwrap().assets;
        let status = ops::asset_status(&a, &text, &assets).unwrap();
        assert_eq!(status.not_recorded, ["assets/p.pdf"]);
    }
}

/// A file that isn't media is left out, and that is no failure to try again. The
/// image beside it arrives, whether the daemon fast-forwards or merges.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_may_not_be_written_is_skipped() {
    let (_tmp, a, remote) = setup().await;
    let server = remote.store();
    let unwanted = [
        ".zdir/.zshenv",
        ".zshenv",
        ".verso.a/x.png",
        "Library/x.plist",
    ];
    let shown = unwanted.iter().chain([&PIC]);
    let shown: String = shown.map(|path| format!("\n![x]({path})\n")).collect();
    let push = |text: &str, data: &[u8]| {
        let image = pic(&server, data);
        let entry = |path: &str| AssetEntry {
            path: path.to_string(),
            ..image.clone()
        };
        let mut assets: Vec<_> = unwanted.iter().map(|path| entry(path)).collect();
        assets.push(image.clone());
        assets.sort_by(|a, b| a.path.cmp(&b.path));
        let head = remote.head();
        let id = revision(&server, &[&head], &contributor("Bob"), text, assets);
        server.write_head(&id).unwrap();
        id
    };
    // The user has one of the files, with contents that the first revision has.
    std::fs::write(a.root.join(".zshenv"), b"v1").unwrap();
    let text = format!("{BASE}{shown}");
    let id = register(&a);
    let syncer = Syncer::default();
    for data in [b"v1", b"v2"] {
        let head = push(&text, data);
        let last = syncer.sync(&id, &a, SyncRequest::default()).await.unwrap();
        assert_eq!(last.report.state, SyncState::Synced);
        assert_eq!(last.report.asset_restore_error, None);
        assert!(last.report.asset_retry.is_none());
        assert_eq!(a.read_head().unwrap().unwrap(), head);
        assert_eq!(std::fs::read(a.root.join(PIC)).unwrap(), data);
    }

    let ours = format!("# Ours\n\n{text}");
    let head = a.read_head().unwrap().unwrap();
    let assets = a.read_revision(&head).unwrap().assets;
    commit_with_assets(&a, &contributor("Ann"), &ours, assets);
    push(&format!("{text}\nTheirs.\n"), b"v3");
    let last = syncer.sync(&id, &a, SyncRequest::default()).await.unwrap();
    assert_eq!(last.report.state, SyncState::Synced);
    assert_eq!(last.report.change, HeadChange::Merge);
    assert_eq!(last.report.asset_restore_error, None);
    assert_eq!(std::fs::read(a.root.join(PIC)).unwrap(), b"v3");
    let merged = a.read_revision(&a.read_head().unwrap().unwrap()).unwrap();
    assert_eq!(merged.assets.len(), unwanted.len() + 1);

    assert_eq!(std::fs::read(a.root.join(".zshenv")).unwrap(), b"v1");
    for path in unwanted.iter().filter(|path| **path != ".zshenv") {
        assert!(!a.root.join(path).exists(), "{path}");
    }
}

/// The command a conflict suggests leaves the winning image on disk.
#[tokio::test(flavor = "multi_thread")]
async fn a_manual_merge_restores_the_image_that_won() {
    let (_tmp, a, remote) = both_change_the_image().await;
    set_auto_resolve(&a, false);
    let theirs = remote.head();
    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Conflict);

    let options = cli::MergeOptions::default();
    cli::cmd_merge(
        a.working_copy_path(),
        cli::MergeSource::Revision(theirs),
        options,
        true,
    )
    .unwrap();
    assert_eq!(std::fs::read(a.root.join(PIC)).unwrap(), b"theirs");
    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Synced);
    assert!(report.pushed);
    assert_eq!(remote.head(), a.read_head().unwrap().unwrap());
}

/// Asset files are read only when there is something to bring in. A bad
/// `assets_dirs`, which makes looking at them fail, shows when they are.
#[tokio::test(flavor = "multi_thread")]
async fn an_up_to_date_sync_does_not_read_assets() {
    let (_tmp, a, remote) = setup().await;
    let mut config = a.read_config().unwrap();
    config.document.assets_dir = None;
    config.document.assets_dirs = Some(vec!["/elsewhere".to_string()]);
    a.write_config(&config).unwrap();

    let report = sync_document(&a, "origin", None).await.unwrap();
    assert_eq!(report.state, SyncState::Synced);
    push_from_elsewhere(&remote, &BASE.replace("Third.", "3rd."));
    let err = sync_document(&a, "origin", None).await.unwrap_err();
    assert!(format!("{err:#}").contains("/elsewhere"), "{err:#}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replica_with_no_revisions_keeps_whitespace_and_a_missing_file() {
    let (tmp, a, _remote) = setup().await;
    for (name, text) in [("blank", Some("  \n")), ("gone", None)] {
        let fresh = replica(tmp.path(), name);
        same_remotes(&a, &fresh);
        match text {
            Some(text) => std::fs::write(fresh.working_copy_path(), text).unwrap(),
            None => std::fs::remove_file(fresh.working_copy_path()).unwrap(),
        }
        let report = sync_document(&fresh, "origin", None).await.unwrap();
        assert_eq!(report.state, SyncState::RemoteAhead, "{name}");
        assert_eq!(fresh.read_head().unwrap(), None, "{name}");
        let now = std::fs::read_to_string(fresh.working_copy_path()).ok();
        assert_eq!(now.as_deref(), text, "{name}");
    }
}

/// A store that `unpack --force` put in the place of the one that is syncing.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_is_not_applied_once_the_remote_was_changed() {
    let (_tmp, a, remote) = setup().await;
    push_from_elsewhere(&remote, &BASE.replace("Third.", "3rd."));
    let before = snapshot(&a);
    let lock = tokio::sync::Mutex::new(());
    let options = SyncOptions {
        write_lock: Some(&lock),
        ..Default::default()
    };
    // The sync has fetched, and waits to apply that.
    let held = lock.lock().await;
    let change = async {
        while remote.pulls() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let mut config = a.read_config().unwrap();
        config.remotes.get_mut("origin").unwrap().doc_id = "another".into();
        a.write_config(&config).unwrap();
        drop(held);
    };
    let (result, ()) = tokio::join!(sync_document_with(&a, "origin", options, |_| {}), change);
    let err = format!("{:#}", result.unwrap_err());
    assert!(err.contains("the remote was changed"), "{err}");
    assert_eq!(snapshot(&a), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_is_not_applied_once_the_document_was_excluded() {
    let (_tmp, a, remote) = setup().await;
    // Something to bring in of each kind, and something to push.
    let base = remote.head();
    push_from_elsewhere(&remote, &BASE.replace("Third.", "3rd."));
    let server = remote.store();
    let bob = contributor("Bob");
    for record in [comment("c1", &base, &bob), suggestion("s1", &base, &bob)] {
        server.append_comment(&record.to_string()).unwrap();
    }
    commit(&a, &contributor("Ann"), &BASE.replace("First", "1st"));
    let (before, remote_before) = (snapshot(&a), snapshot(&server));
    let lock = tokio::sync::Mutex::new(());
    let id = register(&a);
    let syncer = Syncer::default();
    let request = || SyncRequest {
        write_lock: Some(&lock),
        is_background: true,
        ..Default::default()
    };
    // The sync has fetched, and waits to apply that.
    let held = lock.lock().await;
    let exclude = async {
        while remote.pulls() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        a.set_excluded(true).unwrap();
        drop(held);
    };
    let (result, ()) = tokio::join!(syncer.sync(&id, &a, request()), exclude);
    let err = format!("{:#}", result.err().unwrap());
    assert!(err.contains("excluded from syncing during"), "{err}");
    assert_eq!(snapshot(&a), before);
    assert_eq!((remote.pushes(), snapshot(&server)), (0, remote_before));

    // It was only the exclusion that held all of it back.
    a.set_excluded(false).unwrap();
    syncer.sync(&id, &a, request()).await.unwrap();
    assert_eq!(ids(&a), ["c1", "s1"]);
    assert_eq!(remote.pushes(), 1);
    assert_eq!(remote.head(), a.read_head().unwrap().unwrap());
}

/// The document keeps its ID, but the sync is of the files at the old path.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_is_not_applied_once_the_document_was_relocated() {
    let (tmp, a, remote) = setup().await;
    push_from_elsewhere(&remote, &BASE.replace("Third.", "3rd."));
    commit(&a, &contributor("Ann"), &BASE.replace("First", "1st"));
    let id = register(&a);
    let (before, remote_before) = (snapshot(&a), snapshot(&remote.store()));
    let new = clone(&a, tmp.path(), "relocated");
    new.write_config(&a.read_config().unwrap()).unwrap();
    let lock = tokio::sync::Mutex::new(());
    let syncer = Syncer::default();
    let request = || SyncRequest {
        write_lock: Some(&lock),
        ..Default::default()
    };
    // The sync has fetched, and waits to apply that.
    let held = lock.lock().await;
    let relocate = async {
        while remote.pulls() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // The old store stays behind.
        let file = a.working_copy_path();
        let content = std::fs::read(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        crate::index::relocate(&id, &new.working_copy_path(), false).unwrap();
        std::fs::write(&file, content).unwrap();
        drop(held);
    };
    let (result, ()) = tokio::join!(syncer.sync(&id, &a, request()), relocate);
    let err = format!("{:#}", result.err().unwrap());
    assert!(err.contains("relocated during the sync"), "{err}");
    assert_eq!(snapshot(&a), before);
    assert_eq!(remote.pushes(), 0);
    assert_eq!(snapshot(&remote.store()), remote_before);
    assert!(
        syncer.last(&id).is_none(),
        "not an outcome of the new files"
    );
    let config = a.read_config().unwrap();
    let origin = &config.remotes["origin"];
    let err = ensure_may_push(&a, "origin", origin, Some(&id)).unwrap_err();
    assert!(err.to_string().contains("relocated"), "{err}");
    syncer.sync(&id, &new, request()).await.unwrap();
}

/// The remote doesn't have a name that was withheld from it, so the next sync
/// must not take it for pushed.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_name_is_pushed_once_pushing_is_allowed_again() {
    let (_tmp, a, remote) = setup().await;
    let set = |name: &str, auto_push| {
        let mut config = a.read_config().unwrap();
        let ann = contributor("Ann");
        config.author = Some(verso_core::store::AuthorConfig {
            name: name.into(),
            email: ann.email,
        });
        config.sync.auto_push = Some(auto_push);
        a.write_config(&config).unwrap();
    };
    let id = register(&a);
    let syncer = Syncer::default();
    let sync = || {
        let request = SyncRequest {
            is_background: true,
            ..Default::default()
        };
        syncer.sync(&id, &a, request)
    };
    let name = || remote.store().read_contributors().unwrap()[0].name.clone();
    let state = || LocalState::read(&a).unwrap().unwrap();
    set("Ann", true);
    sync().await.unwrap();
    set("Anna", false);
    // A rename alone calls for a sync, although the two sides look the same.
    let same = RemoteState {
        head: state().head,
        comments_digest: state().comments_digest,
    };
    assert!(needs_sync(&state(), &same, syncer.last(&id).as_ref()));
    let report = sync().await.unwrap().report;
    assert_eq!((report.author, report.unpushed), (None, false));
    assert_eq!(name(), "Ann");
    assert!(!needs_sync(&state(), &same, syncer.last(&id).as_ref()));
    set("Anna", true);
    sync().await.unwrap();
    assert_eq!(name(), "Anna");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_stops_when_the_remote_was_changed() {
    let (_tmp, a, remote) = setup().await;
    commit(&a, &contributor("Ann"), &BASE.replace("First", "1st"));
    // During the first push, Bob pushes and the origin is pointed elsewhere.
    let config_path = a.verso_dir().join("config.toml");
    remote.before_next_push(move |server| {
        let head = server.read_head().unwrap().unwrap();
        let theirs = BASE.replace("Third.", "3rd.");
        let id = revision(server, &[&head], &contributor("Bob"), &theirs, Vec::new());
        server.write_head(&id).unwrap();
        let config = std::fs::read_to_string(&config_path).unwrap();
        let moved = config.replace("http://127.0.0.1:", "http://127.0.0.1:1#");
        std::fs::write(&config_path, moved).unwrap();
    });

    let err = sync_document(&a, "origin", None).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("the remote was changed"),
        "{err:#}"
    );
    assert_eq!(remote.pushes(), 1, "only the refused one");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_made_after_opting_out_during_a_sync_is_not_pushed() {
    for turn_off in [
        |config: &mut verso_core::store::Config| config.sync.auto_push = Some(false),
        |config: &mut verso_core::store::Config| {
            config.remotes.get_mut("origin").unwrap().doc_id = "another".into();
        },
    ] {
        let (_tmp, a, remote) = setup().await;
        let before = remote.head();
        let ours = BASE.replace("First", "1st");
        commit(&a, &contributor("Ann"), &ours);
        // Called between the fetch and the push.
        let opt_out = |_: &SyncReport| {
            let mut config = a.read_config().unwrap();
            turn_off(&mut config);
            a.write_config(&config).unwrap();
            commit(&a, &contributor("Ann"), &ours.replace("1st", "Private"));
        };
        let options = SyncOptions::default();
        let result = sync_document_with(&a, "origin", options, opt_out).await;
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("during the sync"), "{err}");
        assert_eq!((remote.pushes(), remote.head()), (0, before));
    }
}

/// The error of a sync that merged twice, each over the edit distance cap,
/// and then failed with `e`.
pub(crate) fn failed_after_two_merges(e: anyhow::Error, store: &Store) -> anyhow::Error {
    let discarded = ["0123456789abcdef", "ba9876543210fedc"].map(|rev_id| DiscardedText {
        rev_id: rev_id.to_string(),
        lww_count: 1,
        whole_document: true,
    });
    failed_after_merge(e, &discarded, store)
}
