//! `verso share` with an owner key and `verso unshare` (protocol §3.6), against
//! a server in this process that checks every request against a GraphQL schema:
//! the one in `spec/`, or the one from before owner keys. No request leaves this
//! machine, and each test has its own `HOME`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use apollo_compiler::validation::Valid;
use apollo_compiler::{request, ExecutableDocument, Schema};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const KEY_FILE: &str = ".verso/owner-keys.jsonl";

// ---------------------------------------------------------------------------
// The server
// ---------------------------------------------------------------------------

/// What goes wrong with the next `createDocument`.
#[derive(Clone, Default, PartialEq)]
enum Trouble {
    #[default]
    None,
    /// It is stored, but the answer is lost.
    LostReply,
    /// It never arrives.
    LostRequest,
    /// It is refused, with an error that repeats the whole request.
    Echo,
    /// The same with status 500, and each character of the key as a JSON escape.
    EscapedEcho,
    /// It is redirected to this address.
    Redirect(String),
}

struct Doc {
    head: String,
    /// What a `pull` returns.
    pull: Value,
    key_hash: Option<String>,
}

#[derive(Default)]
struct State {
    docs: HashMap<String, Doc>,
    deleted: HashSet<String>,
    /// Hashes of the keys of deleted documents.
    spent: HashSet<String>,
    created: usize,
    trouble: Trouble,
    /// Whether it can't say what it supports.
    is_unwell: bool,
    /// Whether the next answer to `deleteDocument` is lost.
    is_deletion_lost: bool,
    /// Whether `deleteDocument` fails without deleting anything, or saying so.
    is_deletion_failing: bool,
    /// Whether it refuses to delete anything for now.
    is_limited: bool,
    /// The HTTP status of errors with a code.
    coded_status: StatusCode,
    /// Where every request is redirected to.
    moved_to: Option<String>,
    /// The body of every request.
    requests: Vec<Value>,
}

struct Server {
    url: String,
    state: Arc<Mutex<State>>,
}

fn hash(key: &Value) -> String {
    hex::encode(Sha256::digest(key.as_str().unwrap()))
}

fn error(message: &str, code: &str) -> Value {
    json!({ "data": null, "errors": [{ "message": message, "extensions": { "code": code } }] })
}

impl Server {
    fn new() -> Self {
        let spec = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/sync.graphql");
        Self::with_schema(&std::fs::read_to_string(spec).unwrap())
    }

    /// One from before owner keys.
    fn old() -> Self {
        Self::with_schema(include_str!("fixtures/sync-before-owner-keys.graphql"))
    }

    fn with_schema(sdl: &str) -> Self {
        let schema = Arc::new(Schema::parse_and_validate(sdl, "schema.graphql").unwrap());
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let answer = move |axum::Json(req): axum::Json<Value>| {
                    let response = respond(&schema, &mut shared.lock().unwrap(), req);
                    async { response }
                };
                // At any path, like a server that is after keys.
                let app = axum::Router::new().fallback(axum::routing::post(answer));
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                axum::serve(listener, app).await.unwrap();
            });
        });
        Server { url, state }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Send a request as any other client could.
    fn post(&self, query: &str, variables: Value) -> Value {
        let body = json!({ "query": query, "variables": variables }).to_string();
        let addr = self.url.strip_prefix("http://").unwrap();
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        use std::io::{Read, Write};
        write!(
            stream,
            "POST /graphql HTTP/1.0\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    }

    fn delete(&self, id: &str, key: &str) -> Value {
        let query =
            "mutation D($id: ID!, $ownerKey: String!) { deleteDocument(id: $id, ownerKey: $ownerKey) { id } }";
        self.post(query, json!({ "id": id, "ownerKey": key }))
    }

    /// The only document's ID.
    fn only_doc(&self) -> String {
        let state = self.state();
        assert_eq!(state.docs.len(), 1);
        state.docs.keys().next().unwrap().clone()
    }
}

/// Refuse what the schema doesn't have, with the request in the message as the
/// worst GraphQL library would, and else run it.
fn respond(schema: &Valid<Schema>, state: &mut State, req: Value) -> Response {
    state.requests.push(req.clone());
    if let Some(to) = state.moved_to.clone() {
        return (StatusCode::PERMANENT_REDIRECT, [(header::LOCATION, to)]).into_response();
    }
    let status = state.coded_status;
    let coded = |error: Value| (status, axum::Json(error)).into_response();
    let refuse = |message: String| {
        let message = format!("{message}; request: {req}");
        axum::Json(json!({ "errors": [{ "message": message }] })).into_response()
    };
    let query = req["query"].as_str().unwrap();
    let document = match ExecutableDocument::parse_and_validate(schema, query, "query.graphql") {
        Ok(document) => document,
        Err(e) => return refuse(e.to_string()),
    };
    let operation = document.operations.get(None).unwrap();
    let variables = serde_json::from_value(req["variables"].clone()).unwrap();
    if let Err(e) = request::coerce_variable_values(schema, operation, &variables) {
        return refuse(e.message().to_string());
    }
    let is = |field: &str| query.contains(&format!("{field}("));
    let vars = &req["variables"];
    if query.contains("capabilities") {
        if state.is_unwell {
            // Like a proxy that shows the request, or says where it failed.
            let page = json!({ "errors": [{ "message": query, "path": ["capabilities"] }] });
            return (StatusCode::BAD_GATEWAY, page.to_string()).into_response();
        }
        let data = json!({ "capabilities": { "features": ["ownerKeys"] } });
        return axum::Json(json!({ "data": data })).into_response();
    }
    if is("createDocument") {
        let trouble = std::mem::take(&mut state.trouble);
        match trouble {
            Trouble::Echo => return refuse("no".into()),
            Trouble::EscapedEcho => {
                let key = vars["input"]["ownerKey"].as_str().unwrap();
                let escaped: String = key.bytes().map(|b| format!("\\u{b:04x}")).collect();
                let body = format!(r#"{{"errors":[{{"message":"{escaped}"}}]}}"#);
                return (StatusCode::INTERNAL_SERVER_ERROR, body).into_response();
            }
            Trouble::Redirect(to) => {
                return (StatusCode::PERMANENT_REDIRECT, [(header::LOCATION, to)]).into_response();
            }
            Trouble::LostRequest => return StatusCode::BAD_GATEWAY.into_response(),
            _ => {}
        }
        let answer = create(state, &vars["input"]);
        if trouble == Trouble::LostReply {
            return StatusCode::BAD_GATEWAY.into_response();
        }
        if answer.get("errors").is_some() {
            return coded(answer);
        }
        return axum::Json(answer).into_response();
    }
    if is("documentByOwnerKey") {
        let key = hash(&vars["ownerKey"]);
        if state.spent.contains(&key) {
            return coded(error("It was deleted", "DOCUMENT_DELETED"));
        }
        let mut docs = state.docs.iter();
        let found = docs.find(|(_, d)| d.key_hash.as_ref() == Some(&key));
        let found = found.map(|(id, _)| json!({ "id": id }));
        return axum::Json(json!({ "data": { "documentByOwnerKey": found } })).into_response();
    }
    if is("documentSyncStates") {
        // Leaves out deleted documents, and says that the others changed.
        let ids = vars["ids"].as_array().unwrap().iter();
        let ids = ids.filter(|id| state.docs.contains_key(id.as_str().unwrap()));
        let states = ids.map(|id| json!({ "docId": id, "head": null, "commentsDigest": "" }));
        let states: Vec<_> = states.collect();
        return axum::Json(json!({ "data": { "documentSyncStates": states } })).into_response();
    }

    let id = vars["id"].as_str().unwrap().to_string();
    if state.deleted.contains(&id) {
        return coded(error("It was deleted", "DOCUMENT_DELETED"));
    }
    let data = if is("document") {
        let head = state.docs.get(&id).map(|d| json!({ "head": d.head }));
        json!({ "document": head })
    } else {
        let Some(doc) = state.docs.get_mut(&id) else {
            return axum::Json(json!({ "errors": [{ "message": "no such document" }] }))
                .into_response();
        };
        if is("pull") {
            json!({ "pull": doc.pull })
        } else if is("push") {
            let input = &vars["input"];
            doc.head = input["newHead"].as_str().unwrap().to_string();
            doc.pull["head"] = input["newHead"].clone();
            let new = input["objects"].as_array().unwrap().clone();
            doc.pull["objects"].as_array_mut().unwrap().extend(new);
            json!({ "push": { "head": doc.head, "revisionCount": 1 } })
        } else {
            assert!(is("deleteDocument"), "{query}");
            if state.is_deletion_failing {
                return StatusCode::BAD_GATEWAY.into_response();
            }
            if state.is_limited {
                return coded(error("Too many requests", "RATE_LIMITED"));
            }
            if doc.key_hash.as_ref() != Some(&hash(&vars["ownerKey"])) {
                return coded(error("Wrong key", "OWNER_KEY_REJECTED"));
            }
            let doc = state.docs.remove(&id).unwrap();
            state.deleted.insert(id.clone());
            state.spent.extend(doc.key_hash);
            if std::mem::take(&mut state.is_deletion_lost) {
                return StatusCode::BAD_GATEWAY.into_response();
            }
            json!({ "deleteDocument": { "id": id } })
        }
    };
    axum::Json(json!({ "data": data })).into_response()
}

fn create(state: &mut State, input: &Value) -> Value {
    let key_hash = input.get("ownerKey").map(hash);
    if let Some(key) = &key_hash {
        let mut docs = state.docs.values();
        if state.spent.contains(key) || docs.any(|d| d.key_hash.as_ref() == Some(key)) {
            return error("The key is in use", "OWNER_KEY_IN_USE");
        }
    }
    state.created += 1;
    let id = format!("document{:04}", state.created);
    let head = input["initialHead"].as_str().unwrap().to_string();
    let mut pull = json!({ "head": head });
    for field in [
        "objects",
        "comments",
        "suggestions",
        "contributors",
        "assetBlobs",
    ] {
        pull[field] = input[field].clone();
    }
    let created = json!({ "data": { "createDocument": { "id": id, "head": head } } });
    let doc = Doc {
        head,
        pull,
        key_hash,
    };
    state.docs.insert(id, doc);
    created
}

// ---------------------------------------------------------------------------
// The user
// ---------------------------------------------------------------------------

/// Somebody with a home directory, and the document `work/doc.md` if they wrote it.
struct User {
    tmp: tempfile::TempDir,
    /// All that any command has printed.
    printed: Mutex<String>,
}

impl User {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("work")).unwrap();
        User {
            tmp,
            printed: Mutex::default(),
        }
    }

    fn with_doc() -> Self {
        let user = Self::new();
        user.ok(&["new", "doc.md"]);
        user.commit("Hello.");
        user
    }

    fn path(&self, path: &str) -> PathBuf {
        self.tmp.path().join(path)
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_verso"));
        cmd.args(args)
            .current_dir(self.path("work"))
            .stdin(Stdio::null())
            .env("HOME", self.tmp.path())
            .env("VERSO_HOME", self.path(".verso"))
            .env("VERSO_DAEMON_PORT", "0")
            .env("VERSO_AUTHOR_NAME", "Test")
            .env("VERSO_AUTHOR_EMAIL", "test@example.com")
            .env_remove("VERSO_AGENT")
            .env_remove("VERSO_SERVER")
            // Nothing leaves this machine.
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("NO_PROXY", "127.0.0.1");
        let out = cmd.output().unwrap();
        let mut printed = self.printed.lock().unwrap();
        printed.push_str(&String::from_utf8_lossy(&out.stdout));
        printed.push_str(&String::from_utf8_lossy(&out.stderr));
        out
    }

    /// Run a command that must succeed, and return what it printed.
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "verso {args:?}: {out:?}");
        text(&out)
    }

    /// Run a command that must fail, and return what it printed.
    fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert_eq!(out.status.code(), Some(1), "verso {args:?}: {out:?}");
        text(&out)
    }

    fn commit(&self, line: &str) {
        std::fs::write(self.path("work/doc.md"), format!("# Doc\n\n{line}\n")).unwrap();
        self.ok(&["commit", "doc.md", "-m", "edit"]);
    }

    fn share(&self, server: &Server) -> String {
        self.ok(&["share", "doc.md", "--server", &server.url])
    }

    fn key_file(&self) -> String {
        std::fs::read_to_string(self.path(KEY_FILE)).unwrap_or_default()
    }

    /// The entries of the key file.
    fn keys(&self) -> Vec<Value> {
        let file = self.key_file();
        file.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn config(&self) -> String {
        std::fs::read_to_string(self.path("work/.verso.doc/config.toml")).unwrap()
    }
}

impl Drop for User {
    fn drop(&mut self) {
        // Its own daemon, if a test started one.
        if self.path(".verso/daemon.json").exists() {
            let _ = self.run(&["daemon", "stop"]);
        }
    }
}

fn text(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

fn wait_for(what: &str, mut is_there: impl FnMut() -> bool) {
    let started = Instant::now();
    while !is_there() {
        assert!(started.elapsed() < Duration::from_secs(60), "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---------------------------------------------------------------------------
// Sharing and deleting
// ---------------------------------------------------------------------------

#[test]
fn whoever_shared_a_document_can_delete_it() {
    let (server, user) = (Server::new(), User::with_doc());
    let out = user.share(&server);
    assert!(out.contains("verso unshare doc.md"), "{out}");
    let id = server.only_doc();
    let keys = user.keys();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0]["doc_id"], id.as_str());
    assert_eq!(
        server.state().docs[&id].key_hash,
        Some(hash(&keys[0]["key"]))
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(user.path(KEY_FILE)).unwrap();
        assert_eq!(mode.permissions().mode() & 0o777, 0o600);
    }

    let out = user.fails(&["unshare", "doc.md"]);
    assert!(out.contains("--yes"), "{out}");
    assert_eq!(server.only_doc(), id);

    let before = std::fs::read(user.path("work/doc.md")).unwrap();
    let log = user.ok(&["log", "doc.md"]);
    let out = user.ok(&["unshare", "doc.md", "--yes"]);
    assert!(out.contains("Copies that other people"), "{out}");
    assert!(server.state().docs.is_empty());
    assert_eq!(std::fs::read(user.path("work/doc.md")).unwrap(), before);
    assert_eq!(user.ok(&["log", "doc.md"]), log);
    assert!(!user.config().contains(&id), "{}", user.config());
    // The key is kept, as the server could be wrong.
    assert_eq!(user.keys()[0]["key"], keys[0]["key"]);
    assert!(user.keys()[0]["deleted_at"].is_string());

    // The old link doesn't bring the remote back.
    let out = user.fails(&["pull", &format!("{}/d/{id}/doc", server.url)]);
    assert!(out.contains("was deleted from its server"), "{out}");
    assert!(!user.config().contains(&id), "{}", user.config());

    // Sharing again makes another document, with another key.
    user.share(&server);
    assert_ne!(server.only_doc(), id);
    assert_ne!(user.keys()[1]["key"], keys[0]["key"]);

    // Moving the document doesn't matter.
    std::fs::rename(user.path("work"), user.path("moved")).unwrap();
    std::fs::create_dir(user.path("work")).unwrap();
    let link = format!("{}/d/{}", server.url, server.only_doc());
    // The index doesn't know that it is the same, so it takes the link.
    let out = user.fails(&["unshare", "../moved/doc.md", "--yes"]);
    assert!(
        out.contains(&format!("verso unshare --yes '{link}'")),
        "{out}"
    );
    user.ok(&["unshare", &link, "--yes"]);
    assert!(server.state().docs.is_empty());

    // Also by its link, without the file. The link alone didn't say where the
    // moved copy is, so that still has its remote.
    let out = user.fails(&["share", "../moved/doc.md", "--server", &server.url]);
    assert!(out.contains("remove origin"), "{out}");
    user.ok(&["remote", "../moved/doc.md", "remove", "origin"]);
    user.ok(&["share", "../moved/doc.md", "--server", &server.url]);
    std::fs::remove_dir_all(user.path("moved")).unwrap();
    let link = format!("{}/d/{}/doc", server.url, server.only_doc());
    user.ok(&["unshare", &link, "--yes"]);
    assert!(server.state().docs.is_empty());
}

#[test]
fn the_link_is_not_enough_to_delete_a_document() {
    let (server, owner, reader) = (Server::new(), User::with_doc(), User::new());
    owner.share(&server);
    let id = server.only_doc();
    let link = format!("{}/d/{id}/doc", server.url);
    reader.ok(&["pull", &link]);
    let out = reader.fails(&["unshare", &link, "--yes"]);
    assert!(out.contains("Only whoever shared"), "{out}");

    // With the key of another document.
    let other = User::with_doc();
    other.share(&server);
    let file = other.key_file().replace("document0002", &id);
    std::fs::write(reader.path(KEY_FILE), &file).unwrap();
    let out = reader.fails(&["unshare", &link, "--yes"]);
    assert!(out.contains("Wrong key"), "{out}");
    assert_eq!(reader.key_file(), file, "kept, as nothing was deleted");
    assert!(server.state().docs.contains_key(&id));
}

/// It could have been deleted by a request whose answer was lost.
#[test]
fn a_document_that_is_already_deleted_is_cleaned_up() {
    let (server, user) = (Server::new(), User::with_doc());
    user.share(&server);
    let id = server.only_doc();
    server.delete(&id, user.keys()[0]["key"].as_str().unwrap());
    let out = user.ok(&["unshare", "doc.md", "--yes"]);
    assert!(out.contains("already been deleted"), "{out}");
    assert!(user.keys()[0]["deleted_at"].is_string());
    assert!(!user.config().contains(&id));
    // Also by its link, with nothing left to clean up.
    let out = user.ok(&["unshare", &format!("{}/d/{id}", server.url), "--yes"]);
    assert!(out.contains("already been deleted"), "{out}");
}

// ---------------------------------------------------------------------------
// Other versions
// ---------------------------------------------------------------------------

#[test]
fn a_server_without_owner_keys_never_gets_one() {
    let (server, user) = (Server::old(), User::with_doc());
    let out = user.share(&server);
    assert!(out.contains("doesn't have owner keys"), "{out}");
    server.only_doc();
    assert_eq!(user.key_file(), "");
    user.commit("More.");
    user.ok(&["push", "doc.md"]);
    let sent = json!(server.state().requests).to_string();
    assert!(!sent.contains("verso_owner_"), "{sent}");
    let out = user.fails(&["unshare", "doc.md", "--yes"]);
    assert!(out.contains("with an older verso"), "{out}");
    assert!(user
        .ok(&["share", "doc.md", "--server", &server.url])
        .contains(&server.url));

    // Not even if there is a key, such as from before the server was replaced.
    let id = server.only_doc();
    let entry = json!({
        "key": format!("verso_owner_{}", "5".repeat(64)), "url": server.url, "doc_id": id,
        "initial_head": "x", "created_at": "2026-01-01T00:00:00Z",
    });
    let mut unknown = entry.clone();
    unknown["doc_id"] = Value::Null;
    for entry in [entry, unknown] {
        std::fs::write(user.path(KEY_FILE), entry.to_string()).unwrap();
        let out = user.fails(&["unshare", "doc.md", "--yes"]);
        assert!(out.contains("doesn't have owner keys"), "{out}");
    }
    let sent = json!(server.state().requests).to_string();
    assert!(!sent.contains("verso_owner_"), "{sent}");
}

/// Also with `--quiet`, as it can't be made up for later.
#[test]
fn a_missing_key_is_always_mentioned() {
    let (server, user) = (Server::old(), User::with_doc());
    let out = user.ok(&["--quiet", "share", "doc.md", "--server", &server.url]);
    assert!(out.contains("doesn't have owner keys"), "{out}");
}

/// What a client from before owner keys sends still works, and gives the
/// document no key.
#[test]
fn an_older_client_can_share_on_a_new_server() {
    // From the CLI before owner keys.
    const CREATE: &str = "mutation CreateDocument($input: CreateDocumentInput!) {
        createDocument(input: $input) { id head }
    }";
    let (old, new) = (Server::old(), Server::new());
    let user = User::with_doc();
    user.share(&old);
    // On the old server, the CLI sends what the older one did.
    let requests = old.state().requests.clone();
    let mut requests = requests.iter();
    let create = requests.find(|r| r["query"].as_str().unwrap().contains("createDocument"));
    let answer = new.post(CREATE, create.unwrap()["variables"].clone());
    let id = answer["data"]["createDocument"]["id"].as_str().unwrap();
    assert_eq!(new.state().docs[id].key_hash, None);

    let key = format!("verso_owner_{}", "0".repeat(64));
    let answer = new.delete(id, &key);
    assert_eq!(
        answer["errors"][0]["extensions"]["code"],
        "OWNER_KEY_REJECTED"
    );
    assert_eq!(new.only_doc(), id);
}

/// Otherwise the document would never get a key.
#[test]
fn a_server_that_cannot_answer_does_not_count_as_one_without_keys() {
    let (server, user) = (Server::new(), User::with_doc());
    server.state().is_unwell = true;
    let share = ["share", "doc.md", "--server", &server.url];
    let out = user.fails(&share);
    assert!(out.contains("nothing was shared"), "{out}");
    assert_eq!(server.state().created, 0);
    user.ok(&[&share[..], &["--no-owner-key"]].concat());
    let id = server.only_doc();
    assert_eq!(server.state().docs[&id].key_hash, None);
}

// ---------------------------------------------------------------------------
// Saving the key
// ---------------------------------------------------------------------------

#[test]
fn a_lost_reply_loses_neither_the_key_nor_the_document() {
    for trouble in [Trouble::LostReply, Trouble::LostRequest] {
        let is_stored = trouble == Trouble::LostReply;
        let (server, user) = (Server::new(), User::with_doc());
        server.state().trouble = trouble;
        let share = ["share", "doc.md", "--server", &server.url];
        let out = user.fails(&share);
        assert!(out.contains("may be on the server all the same"), "{out}");
        assert!(out.contains("`verso unshare doc.md`"), "{out}");
        let key = user.keys()[0]["key"].clone();
        assert!(user.keys()[0]["doc_id"].is_null());

        user.commit("Changed since.");
        let out = user.ok(&share);
        assert_eq!(out.contains("an earlier `verso share`"), is_stored, "{out}");
        let id = server.only_doc();
        assert_eq!(server.state().created, 1);
        assert!(out.contains(&format!("{}/d/{id}/doc", server.url)), "{out}");
        assert_eq!(user.keys().len(), 1);
        assert_eq!(user.keys()[0]["key"], key);
        assert_eq!(user.keys()[0]["doc_id"], id.as_str());
        let head = server.state().docs[&id].head.clone();
        assert!(user.ok(&["log", "doc.md"]).contains(&head[..8]));
        user.ok(&["unshare", "doc.md", "--yes"]);
        assert!(server.state().docs.is_empty());
    }
}

/// Whoever changes their mind then doesn't have to share it first.
#[test]
fn a_file_with_a_lost_reply_is_told_its_link() {
    let (server, user) = (Server::new(), User::with_doc());
    let share = ["share", "doc.md", "--server", &server.url];
    let unshare = ["unshare", "doc.md", "--yes"];
    server.state().trouble = Trouble::LostRequest;
    user.fails(&share);
    let out = user.fails(&unshare);
    assert!(out.contains("the server has no document"), "{out}");
    server.state().trouble = Trouble::LostReply;
    user.fails(&share);
    let id = server.only_doc();
    let link = format!("{}/d/{id}", server.url);

    // The file alone never deletes it, also if the name is mistyped.
    let command = format!("verso unshare '{link}'");
    for args in [&unshare[..], &["unshare", "doc.md", "--remote", "orign"]] {
        let out = user.fails(args);
        assert!(out.contains(&command), "{out}");
    }
    let by_link = ["unshare", &link, "--yes"];
    server.state().is_limited = true;
    user.fails(&by_link);
    server.state().is_limited = false;
    // `verso share` would still find it.
    assert!(user.keys()[0]["doc_id"].is_null());
    assert_eq!(server.only_doc(), id);

    server.state().is_deletion_lost = true;
    let out = user.fails(&by_link);
    assert!(out.contains("again to find out"), "{out}");
    let out = user.fails(&unshare);
    assert!(out.contains("already deleted from the server"), "{out}");
    let out = user.ok(&by_link);
    assert!(out.contains(&format!("{link} had already been")), "{out}");
    assert!(server.state().docs.is_empty());
    assert!(user.keys()[0]["deleted_at"].is_string());
    let out = user.fails(&unshare);
    assert!(out.contains("remote 'origin' not found"), "{out}");
}

/// The hint of a failed `verso share` must not have an older document deleted.
#[test]
fn a_share_that_never_arrived_does_not_delete_an_older_document() {
    for is_first_lost in [false, true] {
        let (one, two, user) = (Server::new(), Server::new(), User::with_doc());
        if is_first_lost {
            one.state().trouble = Trouble::LostReply;
            user.fails(&["share", "doc.md", "--server", &one.url]);
        } else {
            user.share(&one);
            user.ok(&["remote", "doc.md", "remove", "origin"]);
        }
        let link = format!("{}/d/{}", one.url, one.only_doc());
        two.state().trouble = Trouble::LostRequest;
        user.fails(&["share", "doc.md", "--server", &two.url]);
        for _ in 0..2 {
            let out = user.fails(&["unshare", "doc.md", "--yes"]);
            assert!(out.contains(&link), "{out}");
        }
        one.only_doc();
        user.ok(&["unshare", &link, "--yes"]);
        assert!(one.state().docs.is_empty());
    }
}

/// The document of the lost reply isn't the one that was deleted first.
#[test]
fn unshare_twice_does_not_delete_the_document_of_another_remote() {
    let (one, two, user) = (Server::new(), Server::new(), User::with_doc());
    user.share(&two);
    one.state().trouble = Trouble::LostReply;
    let out = user.fails(&share_as_work(&one));
    // It must not name the command that deletes the other one.
    assert!(
        out.contains("`verso unshare --remote=work doc.md`"),
        "{out}"
    );
    let link = format!("{}/d/{}", one.url, one.only_doc());
    let out = user.fails(&["unshare", "--remote=work", "doc.md", "--yes"]);
    assert!(out.contains(&link), "{out}");
    two.only_doc();
    user.ok(&["unshare", "doc.md", "--yes"]);
    assert!(two.state().docs.is_empty());
    let out = user.fails(&["unshare", "doc.md", "--yes"]);
    assert!(out.contains(&link), "{out}");
    one.only_doc();
}

/// No key says that there was a later share.
#[test]
fn a_share_without_a_key_does_not_delete_an_older_document() {
    for is_old in [false, true] {
        let two = if is_old { Server::old() } else { Server::new() };
        let (one, user) = (Server::new(), User::with_doc());
        one.state().trouble = Trouble::LostReply;
        user.fails(&["share", "doc.md", "--server", &one.url]);
        two.state().trouble = Trouble::LostReply;
        let share = ["share", "doc.md", "--server", &two.url, "--no-owner-key"];
        let out = user.fails(&share[..if is_old { 4 } else { 5 }]);
        // Nothing can find it.
        assert!(out.contains("may be on the server all the same"), "{out}");
        assert!(out.contains("no owner key"), "{out}");
        assert!(!out.contains("verso unshare"), "{out}");
        let out = user.fails(&["unshare", "doc.md", "--yes"]);
        assert!(out.contains(&one.only_doc()), "{out}");
        two.only_doc();
    }
}

/// Running it once more is what it says to do after a lost reply.
#[test]
fn unshare_twice_does_not_delete_an_older_document_with_a_lost_reply() {
    let (one, two, user) = (Server::new(), Server::new(), User::with_doc());
    one.state().trouble = Trouble::LostReply;
    user.fails(&["share", "doc.md", "--server", &one.url]);
    user.share(&two);
    user.ok(&["unshare", "doc.md", "--yes"]);
    assert!(two.state().docs.is_empty());
    let out = user.fails(&["unshare", "doc.md", "--yes"]);
    assert!(
        out.contains(&format!("{}/d/{}", one.url, one.only_doc())),
        "{out}"
    );
}

#[test]
fn unshare_twice_does_not_delete_an_older_document() {
    let (server, user) = (Server::new(), User::with_doc());
    user.share(&server);
    let first = server.only_doc();
    user.ok(&["remote", "doc.md", "remove", "origin"]);
    user.share(&server);
    user.ok(&["unshare", "doc.md", "--yes"]);
    assert_eq!(server.only_doc(), first);
    let out = user.fails(&["unshare", "doc.md", "--yes"]);
    assert!(out.contains(&format!("{}/d/{first}", server.url)), "{out}");
    assert_eq!(server.only_doc(), first);
}

#[test]
fn a_document_of_another_remote_is_not_passed_over() {
    for is_first_lost in [false, true] {
        let (server, user) = (Server::new(), User::with_doc());
        if is_first_lost {
            let elsewhere = Server::new();
            elsewhere.state().trouble = Trouble::LostReply;
            user.fails(&["share", "doc.md", "--server", &elsewhere.url]);
            user.ok(&share_as_work(&server));
            let out = user.fails(&["unshare", "doc.md", "--yes"]);
            let link = format!("{}/d/{}", elsewhere.url, elsewhere.only_doc());
            assert!(out.contains(&link), "{out}");
        } else {
            user.share(&server);
            user.ok(&["remote", "doc.md", "remove", "origin"]);
            user.ok(&share_as_work(&server));
        }
        let ids: Vec<String> = server.state().docs.keys().cloned().collect();
        let out = user.fails(&["unshare", "doc.md", "--yes"]);
        // It was shared as each of them, and has the keys.
        for id in &ids {
            let command = format!("verso unshare '{}/d/{id}'", server.url);
            assert!(out.contains(&command), "{out}");
        }
        assert!(!out.contains("settings also name"), "{out}");
        assert_eq!(server.state().docs.len(), ids.len());
        user.ok(&["unshare", "doc.md", "--remote", "work", "--yes"]);
        assert_eq!(server.state().docs.len(), ids.len() - 1);
    }
}

fn share_as_work(server: &Server) -> [&str; 6] {
    [
        "share",
        "doc.md",
        "--server",
        &server.url,
        "--remote",
        "work",
    ]
}

/// Else it would stay public without anyone knowing.
#[test]
fn share_finds_a_document_whose_deletion_failed() {
    let (server, user) = (Server::new(), User::with_doc());
    server.state().trouble = Trouble::LostReply;
    user.fails(&["share", "doc.md", "--server", &server.url]);
    let id = server.only_doc();
    server.state().is_deletion_failing = true;
    let link = format!("{}/d/{id}", server.url);
    let out = user.fails(&["unshare", &link, "--yes"]);
    assert!(out.contains("again to find out"), "{out}");
    // As after a crash at that moment.
    assert_eq!(user.keys()[0]["deleting"], id.as_str());
    assert!(user.keys()[0]["doc_id"].is_null());
    server.state().is_deletion_failing = false;
    let out = user.share(&server);
    assert!(out.contains(&id), "{out}");
    assert_eq!(server.only_doc(), id);
    user.ok(&["unshare", "doc.md", "--yes"]);
    assert!(server.state().docs.is_empty());
}

/// A folder from somebody else can name any document.
#[test]
fn a_document_that_only_a_remote_names_is_listed_apart() {
    let (server, user) = (Server::new(), User::with_doc());
    user.share(&server);
    let link = format!("{}/d/{}", server.url, server.only_doc());
    user.ok(&["new", "report.md"]);
    user.ok(&["remote", "report.md", "add", "work", &link]);
    let out = user.fails(&["unshare", "report.md", "--yes"]);
    assert!(
        out.contains("settings also name") && out.contains(&link),
        "{out}"
    );
    assert!(!out.contains("was shared before"), "{out}");
    server.only_doc();
}

/// Its config can come from somebody else.
#[test]
fn a_folder_at_the_same_path_is_another_file() {
    let (server, user) = (Server::new(), User::with_doc());
    user.share(&server);
    let id = server.only_doc();
    copy_dir(&user.path("work"), &user.path("other"));
    std::fs::rename(user.path("work"), user.path("original")).unwrap();
    std::fs::rename(user.path("other"), user.path("work")).unwrap();
    let out = user.fails(&["unshare", "doc.md", "--yes"]);
    assert!(out.contains("isn't known as the file"), "{out}");
    assert_eq!(server.only_doc(), id);
    std::fs::remove_dir_all(user.path("work")).unwrap();
    std::fs::rename(user.path("original"), user.path("work")).unwrap();
    user.ok(&["unshare", "doc.md", "--yes"]);
    assert!(server.state().docs.is_empty());
}

/// A path can have anything in it.
#[cfg(unix)]
#[test]
fn a_hint_has_no_control_characters() {
    let (server, user) = (Server::new(), User::with_doc());
    let dir = "a\x1b[2J\nb";
    copy_dir(&user.path("work"), &user.path(&format!("work/../{dir}")));
    let file = format!("../{dir}/doc.md");
    server.state().trouble = Trouble::LostReply;
    let out = user.fails(&["share", &file, "--server", &server.url]);
    let hint = &out[out.find("hint: the document may be").unwrap()..];
    assert!(
        !hint.contains('\x1b') && !hint.contains("unshare"),
        "{hint:?}"
    );
}

#[test]
fn a_file_with_two_lost_replies_is_told_both_links() {
    let (one, two, user) = (Server::new(), Server::new(), User::with_doc());
    for server in [&one, &two] {
        server.state().trouble = Trouble::LostReply;
        user.fails(&["share", "doc.md", "--server", &server.url]);
    }
    let link = |server: &Server| format!("{}/d/{}", server.url, server.only_doc());
    let out = user.fails(&["unshare", "doc.md", "--yes"]);
    assert!(
        out.contains(&link(&one)) && out.contains(&link(&two)),
        "{out}"
    );
    // If one of them can't say, it still shows the other.
    two.state().is_unwell = true;
    let out = user.fails(&["unshare", "doc.md", "--yes"]);
    assert!(out.contains("could not find out"), "{out}");
    assert!(out.contains(&link(&one)), "{out}");
}

/// It isn't known as the same copy, but nothing else can tell the link.
#[test]
fn a_moved_file_with_a_lost_reply_is_told_its_link() {
    let (server, user) = (Server::new(), User::with_doc());
    server.state().trouble = Trouble::LostReply;
    user.fails(&["share", "doc.md", "--server", &server.url]);
    let link = format!("{}/d/{}", server.url, server.only_doc());
    let unshare = format!("verso unshare '{link}'");
    std::fs::rename(user.path("work"), user.path("moved")).unwrap();
    std::fs::create_dir(user.path("work")).unwrap();
    let out = user.fails(&["unshare", "../moved/doc.md", "--yes"]);
    assert!(out.contains(&unshare), "{out}");
    let out = user.ok(&["share", "../moved/doc.md", "--server", &server.url]);
    assert!(out.contains(&unshare), "{out}");
    assert_eq!(server.state().docs.len(), 2);
    user.ok(&["unshare", &link, "--yes"]);
    user.ok(&["unshare", "../moved/doc.md", "--yes"]);
    assert!(server.state().docs.is_empty());
}

/// Protocol §3.4 allows both.
#[test]
fn codes_also_count_with_status_400() {
    let (server, user) = (Server::new(), User::with_doc());
    server.state().coded_status = StatusCode::BAD_REQUEST;
    user.share(&server);
    let id = server.only_doc();
    let good = user.key_file();
    let bad = format!("verso_owner_{}", "0".repeat(64));
    let key = user.keys()[0]["key"].as_str().unwrap().to_string();
    std::fs::write(user.path(KEY_FILE), good.replace(&key, &bad)).unwrap();
    let out = user.fails(&["unshare", "doc.md", "--yes"]);
    assert!(out.contains("Wrong key"), "{out}");
    assert!(!out.contains("may have been deleted"), "{out}");

    server.delete(&id, &key);
    user.commit("Too late.");
    let out = user.fails(&["push", "doc.md"]);
    assert!(out.contains("was deleted from its server"), "{out}");
    let out = user.ok(&["status", "doc.md"]);
    assert!(out.contains("The document was deleted"), "{out}");
    std::fs::write(user.path(KEY_FILE), good).unwrap();
    let out = user.ok(&["unshare", "doc.md", "--yes"]);
    assert!(out.contains("already been deleted"), "{out}");
}

/// The key of a lost reply also deletes the document by its link.
#[test]
fn a_document_with_a_lost_reply_can_be_deleted() {
    let (server, user) = (Server::new(), User::with_doc());
    server.state().trouble = Trouble::LostReply;
    user.fails(&["share", "doc.md", "--server", &server.url]);
    let link = format!("{}/d/{}", server.url, server.only_doc());
    // Not even if the reply to that is lost as well.
    server.state().is_deletion_lost = true;
    let out = user.fails(&["unshare", &link, "--yes"]);
    assert!(out.contains("again to find out"), "{out}");
    let out = user.ok(&["unshare", &link, "--yes"]);
    assert!(out.contains("already been deleted"), "{out}");
    assert!(server.state().docs.is_empty());
    // Its key is of no more use.
    user.share(&server);
    server.only_doc();
}

/// `--no-owner-key` is what an error message suggests, so it doesn't make a
/// second copy either.
#[test]
fn a_lost_reply_is_also_found_without_wanting_a_key() {
    let (server, user) = (Server::new(), User::with_doc());
    server.state().trouble = Trouble::LostReply;
    let share = ["share", "doc.md", "--server", &server.url];
    user.fails(&share);
    let without = [&share[..], &["--no-owner-key"]].concat();
    let out = user.ok(&without);
    assert!(out.contains("an earlier `verso share`"), "{out}");
    assert_eq!(server.state().created, 1);

    // If the server can't say, the user has decided.
    let user = User::with_doc();
    server.state().trouble = Trouble::LostReply;
    user.fails(&share);
    server.state().is_unwell = true;
    let out = user.ok(&without);
    assert!(out.contains("another copy"), "{out}");
    assert_eq!(server.state().created, 3);
}

/// Somebody with the key can have deleted it since.
#[test]
fn a_document_deleted_after_a_lost_reply_is_shared_anew() {
    let (server, user) = (Server::new(), User::with_doc());
    server.state().trouble = Trouble::LostReply;
    user.fails(&["share", "doc.md", "--server", &server.url]);
    let key = user.keys()[0]["key"].clone();
    server.delete(&server.only_doc(), key.as_str().unwrap());
    let out = user.share(&server);
    assert!(out.contains("was deleted from the server since"), "{out}");
    server.only_doc();
    let keys = user.keys();
    assert!(keys[0]["deleted_at"].is_string() && keys[0]["key"] == key);
    assert_ne!(keys[1]["key"], key);
}

/// Another document doesn't take the key, or the document, of a lost reply.
#[test]
fn a_lost_reply_is_matched_to_its_own_document() {
    let (server, user) = (Server::new(), User::with_doc());
    server.state().trouble = Trouble::LostReply;
    user.fails(&["share", "doc.md", "--server", &server.url]);
    user.ok(&["new", "other.md"]);
    std::fs::write(user.path("work/other.md"), "# Other\n").unwrap();
    user.ok(&["commit", "other.md", "-m", "other"]);
    user.ok(&["share", "other.md", "--server", &server.url]);
    assert_eq!(server.state().docs.len(), 2);
    assert_eq!(user.keys().len(), 2);
}

/// Not even one with the same history, which would then be published under the
/// link of the other.
#[test]
fn a_lost_reply_is_not_used_for_another_copy() {
    let (server, user) = (Server::new(), User::with_doc());
    server.state().trouble = Trouble::LostReply;
    user.fails(&["share", "doc.md", "--server", &server.url]);
    let first = server.only_doc();
    let head = server.state().docs[&first].head.clone();
    std::fs::create_dir(user.path("work/fork")).unwrap();
    std::fs::copy(user.path("work/doc.md"), user.path("work/fork/doc.md")).unwrap();
    let store = "work/.verso.doc";
    copy_dir(&user.path(store), &user.path("work/fork/.verso.doc"));
    std::fs::write(user.path("work/fork/doc.md"), "# Doc\n\nPrivate.\n").unwrap();
    user.ok(&["commit", "fork/doc.md", "-m", "fork"]);

    let out = user.ok(&["share", "fork/doc.md", "--server", &server.url]);
    assert!(out.contains("another copy of this document"), "{out}");
    let unshare = format!("verso unshare '{}/d/{first}'", server.url);
    assert!(out.contains(&unshare), "{out}");
    assert_eq!(server.state().docs.len(), 2);
    assert_eq!(server.state().docs[&first].head, head);
    // The first copy still finds its own.
    let out = user.share(&server);
    assert!(out.contains(&first), "{out}");
    assert_eq!(server.state().created, 2);
}

/// Not even if it is where the other was.
#[test]
fn a_lost_reply_is_not_used_for_a_copy_moved_to_the_same_path() {
    let (server, user) = (Server::new(), User::with_doc());
    // One copy from before the share, and one from after.
    copy_dir(&user.path("work"), &user.path("before"));
    server.state().trouble = Trouble::LostReply;
    user.fails(&["share", "doc.md", "--server", &server.url]);
    copy_dir(&user.path("work"), &user.path("after"));
    let first = server.only_doc();
    let head = server.state().docs[&first].head.clone();
    std::fs::rename(user.path("work"), user.path("original")).unwrap();

    for (created, fork) in [(2, "before"), (3, "after")] {
        std::fs::rename(user.path(fork), user.path("work")).unwrap();
        user.commit("Private.");
        let out = user.share(&server);
        assert!(
            out.contains("another copy of this document"),
            "{fork}: {out}"
        );
        let unshare = format!("verso unshare '{}/d/{first}'", server.url);
        assert!(out.contains(&unshare), "{fork}: {out}");
        assert_eq!(server.state().created, created, "{fork}");
        assert_eq!(server.state().docs[&first].head, head, "{fork}");
        std::fs::remove_dir_all(user.path("work")).unwrap();
    }

    // Back at its place, the original still finds its own.
    std::fs::rename(user.path("original"), user.path("work")).unwrap();
    let out = user.share(&server);
    assert!(out.contains(&first), "{out}");
    assert_eq!(server.state().created, 3);
    let link = format!("{}/d/{first}", server.url);
    user.ok(&["unshare", &link, "--yes"]);
    assert!(!server.state().docs.contains_key(&first));
}

/// `--yes` skips the question that shows what is deleted.
#[test]
fn a_file_cannot_have_another_document_deleted() {
    let (server, user) = (Server::new(), User::with_doc());
    user.share(&server);
    let id = server.only_doc();
    let link = format!("{}/d/{id}", server.url);
    user.ok(&["new", "report.md"]);
    user.ok(&["remote", "report.md", "add", "origin", &link]);
    let out = user.fails(&["unshare", "report.md", "--yes"]);
    assert!(out.contains("You shared it as doc.md"), "{out}");
    assert!(
        out.contains(&format!("verso unshare --yes '{link}'")),
        "{out}"
    );
    assert_eq!(server.only_doc(), id);

    let out = user.ok(&["unshare", "doc.md", "--yes"]);
    assert!(out.contains("You shared it as doc.md"), "{out}");
    assert!(server.state().docs.is_empty());
}

/// Otherwise the key would be of no more use, though the document is there.
#[test]
fn a_server_that_was_wrong_about_a_deletion_can_still_delete() {
    let (server, user) = (Server::new(), User::with_doc());
    server.state().trouble = Trouble::LostReply;
    user.fails(&["share", "doc.md", "--server", &server.url]);
    let first = server.only_doc();
    let key = hash(&user.keys()[0]["key"]);
    server.state().spent.insert(key.clone());
    user.share(&server);
    assert!(user.keys()[0]["deleted_at"].is_string());
    assert!(user.keys()[0]["doc_id"].is_null());

    server.state().spent.remove(&key);
    let link = format!("{}/d/{first}", server.url);
    user.ok(&["unshare", &link, "--yes"]);
    assert!(!server.state().docs.contains_key(&first));
    assert_eq!(server.state().docs.len(), 1);
}

#[test]
fn a_redirect_or_limit_deletes_nothing_and_says_so() {
    let (server, user) = (Server::new(), User::with_doc());
    user.share(&server);
    let id = server.only_doc();
    let unshare = ["unshare", "doc.md", "--yes"];
    server.state().is_limited = true;
    let out = user.fails(&unshare);
    assert!(out.contains("Too many requests"), "{out}");
    assert!(!out.contains("may have been deleted"), "{out}");
    server.state().is_limited = false;

    // The server moves: its old address redirects to the new one.
    let old = Server::new();
    old.state().moved_to = Some(format!("{}/graphql", server.url));
    let file = user.key_file().replace(&server.url, &old.url);
    std::fs::write(user.path(KEY_FILE), &file).unwrap();
    let config = user.config().replace(&server.url, &old.url);
    std::fs::write(user.path("work/.verso.doc/config.toml"), config).unwrap();
    let out = user.fails(&unshare);
    assert!(out.contains("redirects"), "{out}");
    assert!(out.contains("Nothing was deleted"), "{out}");
    assert!(out.contains("change `url`"), "{out}");
    assert_eq!(server.only_doc(), id);

    // What the message says to do.
    std::fs::write(user.path(KEY_FILE), file.replace(&old.url, &server.url)).unwrap();
    user.ok(&["unshare", &format!("{}/d/{id}", server.url), "--yes"]);
    assert!(server.state().docs.is_empty());
}

/// Also with `--quiet`. The host doesn't exist, and nothing leaves this machine.
#[test]
fn an_unencrypted_connection_is_warned_about() {
    let (server, user) = (Server::new(), User::with_doc());
    let out = user.share(&server);
    assert!(!out.contains("isn't encrypted"), "{out}");

    let other = "http://me:secret@server.invalid";
    let file = user
        .key_file()
        .replace(&server.url, "http://server.invalid");
    std::fs::write(user.path(KEY_FILE), file).unwrap();
    let link = format!("{other}/d/{}", server.only_doc());
    user.ok(&["new", "other.md"]);
    std::fs::write(user.path("work/other.md"), "# Other\n").unwrap();
    user.ok(&["commit", "other.md", "-m", "other"]);
    for args in [
        &["unshare", &link, "--yes"][..],
        &["--quiet", "share", "other.md", "--server", other],
    ] {
        let out = user.fails(args);
        assert_eq!(out.matches("isn't encrypted").count(), 1, "{out}");
        let warning = out.lines().find(|l| l.contains("isn't encrypted"));
        assert!(!warning.unwrap().contains("secret"), "{out}");
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        let to = to.join(path.file_name().unwrap());
        match path.is_dir() {
            true => copy_dir(&path, &to),
            false => drop(std::fs::copy(&path, &to).unwrap()),
        }
    }
}

#[test]
fn nothing_is_shared_if_the_key_cannot_be_saved() {
    let (server, user) = (Server::new(), User::with_doc());
    std::fs::create_dir(user.path(KEY_FILE)).unwrap();
    let share = ["share", "doc.md", "--server", &server.url];
    let out = user.fails(&share);
    assert!(out.contains("owner-keys.jsonl"), "{out}");
    assert!(out.contains("--no-owner-key"), "{out}");
    assert_eq!(server.state().created, 0);
    assert!(!user.config().contains("remotes"));
    user.ok(&[&share[..], &["--no-owner-key"]].concat());
    assert_eq!(server.state().created, 1);
}

// ---------------------------------------------------------------------------
// After a deletion
// ---------------------------------------------------------------------------

/// An old copy keeps its text and history, says why it can't sync, and can't
/// bring the document back.
#[test]
fn a_deleted_document_stays_deleted() {
    let (server, owner, reader) = (Server::new(), User::with_doc(), User::new());
    owner.share(&server);
    let id = server.only_doc();
    let out = reader.ok(&["pull", &format!("{}/d/{id}/doc", server.url)]);
    let file = out.lines().find_map(|l| l.strip_prefix("Downloaded to "));
    let file = file.unwrap().to_string();
    owner.ok(&["unshare", "doc.md", "--yes"]);

    std::fs::write(&file, "# Doc\n\nMine.\n").unwrap();
    reader.ok(&["commit", &file, "-m", "mine"]);
    let share = ["share", &file, "--server", &server.url];
    for args in [&["push", &file][..], &["pull", &file], &share] {
        let out = reader.fails(args);
        assert!(out.contains("was deleted from its server"), "{out}");
        assert!(out.contains("remove origin"), "{out}");
    }
    assert!(server.state().docs.is_empty());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "# Doc\n\nMine.\n");
    let status = reader.ok(&["status", &file]);
    let sync = "Sync: not syncing. The document was deleted from http://";
    assert!(status.contains(sync), "{status}");

    // Naming it in another copy doesn't ask the server, so it changes nothing.
    reader.ok(&["new", "other.md"]);
    let link = format!("{}/d/{id}", server.url);
    reader.ok(&["remote", "other.md", "add", "origin", &link]);
    let status = reader.ok(&["status", &file]);
    assert!(status.contains(sync), "{status}");

    // Only if the user wants that, as a new document of theirs.
    reader.ok(&["remote", &file, "remove", "origin"]);
    reader.ok(&share);
    assert_ne!(server.only_doc(), id);

    // One that never existed isn't said to be deleted.
    let url = format!("{}/d/neverexisted", server.url);
    let out = owner.fails(&["push", "doc.md", &url]);
    assert!(!out.contains("deleted"), "{out}");
}

#[test]
fn the_daemon_stops_syncing_a_deleted_document() {
    let (server, user) = (Server::new(), User::with_doc());
    user.share(&server);
    let id = server.only_doc();
    user.ok(&["daemon", "start"]);
    let head = server.state().docs[&id].head.clone();
    user.commit("Sent by the daemon.");
    wait_for("the daemon's push", || {
        server.state().docs[&id].head != head
    });

    server.delete(&id, user.keys()[0]["key"].as_str().unwrap());
    user.commit("Too late.");
    let log = || std::fs::read_to_string(user.path(".verso/daemon.log")).unwrap();
    wait_for("the daemon's log", || {
        log().contains("was deleted from its server")
    });
    let status = || user.ok(&["status", "doc.md"]);
    wait_for("the status", || {
        status().contains("The document was deleted")
    });

    // It leaves the server alone from now on.
    let count = || server.state().requests.len();
    let mut last = 0;
    wait_for("the daemon to finish", || {
        std::thread::sleep(Duration::from_secs(3));
        std::mem::replace(&mut last, count()) == count()
    });
    user.commit("Not sent.");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(count(), last, "{}", log());
    assert!(server.state().docs.is_empty());
    assert!(user.ok(&["log", "doc.md"]).contains("edit"));
}

/// Same for `verso serve --sync`, whoever deletes it.
#[test]
fn serve_stops_syncing_a_deleted_document() {
    for is_here in [true, false] {
        serve_stops_syncing(is_here);
    }
}

fn serve_stops_syncing(is_deleted_here: bool) {
    let (server, user) = (Server::new(), User::with_doc());
    user.share(&server);
    let id = server.only_doc();
    let log_path = user.path("serve.log");
    let mut child = serve(&user, &log_path);
    let log = || std::fs::read_to_string(&log_path).unwrap();
    wait_for("a sync", || {
        let requests = &server.state().requests;
        let is_pull = |r: &Value| r["query"].as_str().unwrap().contains("pull(");
        requests.iter().any(is_pull)
    });
    let why = match is_deleted_here {
        true => {
            user.ok(&["unshare", "doc.md", "--yes"]);
            // One that was under way can still hear it from the server.
            "sync: stopped: the "
        }
        false => {
            server.delete(&id, user.keys()[0]["key"].as_str().unwrap());
            "sync: stopped: the document was deleted"
        }
    };
    wait_for("the log", || {
        assert!(child.0.try_wait().unwrap().is_none(), "{}", log());
        log().contains(why)
    });
    assert!(log().contains("restart `verso serve`"), "{}", log());
    let count = server.state().requests.len();
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(server.state().requests.len(), count, "{}", log());

    // Not after a restart either, or for another copy: this machine knows.
    if !is_deleted_here {
        drop(child);
        let mut child = serve(&user, &log_path);
        wait_for("the log", || {
            assert!(child.0.try_wait().unwrap().is_none(), "{}", log());
            log().contains("sync: stopped: the document was deleted")
        });
        assert_eq!(server.state().requests.len(), count, "{}", log());
    }
}

/// Killed when dropped.
struct Killed(std::process::Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(user: &User, log_path: &Path) -> Killed {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_verso"));
    let args = ["serve", "doc.md", "--no-open", "--port", "0", "--sync"];
    let child = cmd
        .args(args)
        .args(["--sync-interval", "1s"])
        .current_dir(user.path("work"))
        .env("HOME", user.tmp.path())
        .env("VERSO_HOME", user.path(".verso"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(log_path).unwrap())
        .spawn()
        .unwrap();
    Killed(child)
}

// ---------------------------------------------------------------------------
// Keeping the key secret
// ---------------------------------------------------------------------------

/// For URL parsers, `\\` ends the host as `/` does, so `<other>\\@<server>` is on
/// `other`. A config or link from somebody else can have one.
#[test]
fn a_url_that_looks_like_the_server_gets_no_key() {
    for is_matched in [true, false] {
        let (server, other, user) = (Server::new(), Server::new(), User::with_doc());
        if is_matched {
            user.share(&server);
        } else {
            server.state().trouble = Trouble::LostReply;
            user.fails(&["share", "doc.md", "--server", &server.url]);
        }
        let id = server.only_doc();
        let url = format!("{}\\@{}", other.url, &server.url["http://".len()..]);
        let config = user.config();
        let config = config.split("[remotes").next().unwrap();
        let set_remote = |doc_id: &str| {
            let remote = format!("[remotes.origin]\nurl = '{url}'\ndoc_id = '{doc_id}'\n");
            let path = user.path("work/.verso.doc/config.toml");
            std::fs::write(path, format!("{config}\n{remote}")).unwrap();
        };
        let file = user.key_file();

        set_remote(&id);
        let link = format!("{url}/d/{id}");
        let mut outs = vec![
            user.run(&["unshare", "doc.md"]),
            user.run(&["unshare", "doc.md", "--yes"]),
            user.run(&["unshare", &link, "--yes"]),
        ];
        set_remote("");
        outs.push(user.run(&["share", "doc.md"]));
        let sent = json!(other.state().requests).to_string();
        assert_eq!(sent, "[]", "is_matched: {is_matched}");
        for out in outs {
            assert_eq!(out.status.code(), Some(1), "{out:?}");
            assert!(text(&out).contains("backslash"), "{out:?}");
        }
        assert_eq!(user.key_file(), file);
        assert_eq!(server.only_doc(), id);
    }
}

/// URLs that aren't refused, and get as far as looking for a key: with the
/// server's address as the user name and password, or as the path.
#[test]
fn a_url_with_the_servers_address_gets_only_its_own_keys() {
    for is_matched in [true, false] {
        let (server, other, user) = (Server::new(), Server::new(), User::with_doc());
        // Its documents have other IDs.
        other.state().created = 10;
        if is_matched {
            user.share(&server);
        } else {
            server.state().trouble = Trouble::LostReply;
            user.fails(&["share", "doc.md", "--server", &server.url]);
        }
        let id = server.only_doc();
        let key = user.keys()[0]["key"].as_str().unwrap().to_string();
        let address = |server: &Server| server.url["http://".len()..].to_string();
        let urls = [
            format!("http://{}@{}", address(&server), address(&other)),
            format!("{}/@{}", other.url, address(&server)),
        ];
        for url in &urls {
            let out = user.fails(&["unshare", &format!("{url}/d/{id}"), "--yes"]);
            assert!(out.contains("isn't in"), "{out}");
            // It has a key of its own there from now on, so it asks further.
            user.ok(&["new", "other.md"]);
            std::fs::write(user.path("work/other.md"), "# Other\n").unwrap();
            user.ok(&["commit", "other.md", "-m", "other"]);
            user.ok(&["share", "other.md", "--server", url]);
            let out = user.fails(&["unshare", &format!("{url}/d/{id}"), "--yes"]);
            assert!(out.contains("isn't in"), "{out}");
            std::fs::remove_dir_all(user.path("work/.verso.other")).unwrap();
            std::fs::remove_file(user.path("work/other.md")).unwrap();
        }
        let sent = json!(other.state().requests).to_string();
        assert!(sent.contains("verso_owner_"), "{sent}");
        assert!(!sent.contains(&key), "is_matched: {is_matched}");
        assert_eq!(server.only_doc(), id);

        // The server itself gets it, however its address is written.
        let link = format!("http://me:secret@{}/d/{id}", address(&server));
        let out = user.ok(&["unshare", &link, "--yes"]);
        assert!(!out.contains("secret"), "{out}");
        assert!(server.state().docs.is_empty());
    }
}

/// Every file below `dir`.
fn files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => files(&path, found),
            false => found.push(path),
        }
    }
}

/// The key is in its file and nowhere else: not in the store, a bundle, what the
/// commands print, or the daemon's log.
#[test]
fn the_key_is_only_in_its_file() {
    let (server, user) = (Server::new(), User::with_doc());
    // An error that repeats the request must not show it either.
    let share = ["share", "doc.md", "--server", &server.url];
    server.state().trouble = Trouble::Echo;
    let out = user.fails(&share);
    assert!(out.contains("<owner key>"), "{out}");
    // A clear refusal.
    assert!(!out.contains("may be on the server"), "{out}");
    server.state().trouble = Trouble::EscapedEcho;
    let out = user.fails(&share);
    assert!(out.contains("isn't shown"), "{out}");
    assert!(!out.contains("u0076"), "{out}");
    let elsewhere = Server::new();
    server.state().trouble = Trouble::Redirect(format!("{}/graphql", elsewhere.url));
    let out = user.fails(&share);
    assert!(out.contains("redirects"), "{out}");
    assert!(elsewhere.state().requests.is_empty());

    user.share(&server);
    let key = user.keys()[0]["key"].as_str().unwrap().to_string();
    let id = server.only_doc();
    user.ok(&["daemon", "start"]);
    let head = server.state().docs[&id].head.clone();
    user.commit("More.");
    wait_for("the daemon's push", || {
        server.state().docs[&id].head != head
    });
    for args in [
        &["status", "doc.md"][..],
        &["config", "doc.md", "list"],
        &["remote", "doc.md", "list"],
        &["push", "doc.md"],
        &["pack", "doc.md"],
    ] {
        user.ok(args);
    }
    // Bundles are compressed.
    std::fs::create_dir(user.path("work/unpacked")).unwrap();
    let bundle = user.path("work/unpacked/doc.verso");
    std::fs::copy(user.path("work/doc.verso"), &bundle).unwrap();
    user.ok(&["unpack", bundle.to_str().unwrap()]);
    assert!(user.path("work/unpacked/.verso.doc").is_dir());

    // The digits alone would be as bad.
    let digits = key.strip_prefix("verso_owner_").unwrap().as_bytes();
    let has_key = |bytes: &[u8]| bytes.windows(digits.len()).any(|w| w == digits);
    let mut all = Vec::new();
    files(user.tmp.path(), &mut all);
    let with_key: Vec<_> = all
        .into_iter()
        .filter(|f| std::fs::read(f).is_ok_and(|bytes| has_key(&bytes)))
        .collect();
    assert_eq!(with_key, [user.path(KEY_FILE)]);
    assert!(!has_key(user.printed.lock().unwrap().as_bytes()));
    assert!(user.path(".verso/daemon.log").exists());
}
