//! Integration tests for how `verso share` picks its server.
//! `HOME` is a temp dir, so the user config (`~/.verso/config.toml`)
//! is whatever a test writes there, never the real one.
//!
//! These run the real binary against an in-process mock GraphQL server that
//! counts requests. Proxy env vars point at a closed port so any request that
//! escapes to a non-local host (e.g. the public default) fails instead of
//! publishing.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use verso_core::store::Store;

struct Env {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    work: PathBuf,
}

impl Env {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let env = Env {
            _tmp: tmp,
            home,
            work,
        };
        env.run_ok(&["new", "doc.md"]);
        std::fs::write(env.work.join("doc.md"), "# Doc\n\nHello.\n").unwrap();
        env.run_ok(&["commit", "doc.md", "-m", "init"]);
        env
    }

    /// `verso` in the work dir with stdin closed (not a terminal), no
    /// VERSO_SERVER, and outbound proxies pointed at a dead port.
    fn verso(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_verso"));
        cmd.args(args)
            .current_dir(&self.work)
            .stdin(Stdio::null())
            .env("HOME", &self.home)
            .env_remove("VERSO_HOME")
            .env("VERSO_AUTHOR_NAME", "Test")
            .env_remove("VERSO_AGENT")
            .env("VERSO_AUTHOR_EMAIL", "test@example.com")
            .env_remove("VERSO_SERVER")
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env_remove("https_proxy")
            .env_remove("http_proxy")
            .env_remove("all_proxy")
            .env_remove("no_proxy");
        cmd
    }

    /// Write the user config (`$HOME/.verso/config.toml`).
    fn user_config(&self, toml: &str) {
        let dir = self.home.join(".verso");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), toml).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        self.verso(args).output().unwrap()
    }

    fn run_ok(&self, args: &[&str]) -> Output {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "verso {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn remote_configured(&self) -> bool {
        let config =
            std::fs::read_to_string(self.work.join(".verso.doc/config.toml")).unwrap_or_default();
        config.contains("[remotes")
    }
}

/// Mock `createDocument` server on an ephemeral port, run on its own thread
/// so the blocking `Command::output()` calls don't stall it. A `pull` gets what
/// the last document was created with.
struct MockServer {
    url: String,
    hits: Arc<AtomicUsize>,
    /// How many of the requests were a `createDocument`.
    creates: Arc<AtomicUsize>,
    /// The `head` returned for `createDocument` and `push`, instead of the one
    /// sent. `null` leaves it out.
    wrong_head: Arc<Mutex<Option<Value>>>,
}

impl MockServer {
    fn start() -> Self {
        Self::with_doc_id("mockdoc12345")
    }

    /// A server that gives `doc_id` to the documents it creates.
    fn with_doc_id(doc_id: &'static str) -> Self {
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let creates = Arc::new(AtomicUsize::new(0));
        let create_counter = creates.clone();
        let wrong_head = Arc::new(Mutex::new(None::<Value>));
        let wrong = wrong_head.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let shared = Arc::new(Mutex::new(Value::Null));
                let app = axum::Router::new().route(
                    "/graphql",
                    axum::routing::post(move |axum::Json(req): axum::Json<Value>| {
                        let (counter, shared) = (counter.clone(), shared.clone());
                        let (create_counter, wrong) = (create_counter.clone(), wrong.clone());
                        async move {
                            counter.fetch_add(1, Ordering::SeqCst);
                            let mut shared = shared.lock().unwrap();
                            let query = req["query"].as_str().unwrap();
                            let input = &req["variables"]["input"];
                            if query.contains("capabilities") {
                                // A server without owner keys (see owner_keys.rs).
                                return axum::Json(json!({ "data": {} }));
                            }
                            if query.contains("pull(") {
                                return axum::Json(json!({ "data": { "pull": *shared } }));
                            }
                            if query.contains("document(") {
                                // As if it had stored nothing.
                                return axum::Json(json!({ "data": { "document": null } }));
                            }
                            let answer = |mut result: Value, sent: &Value| {
                                match wrong.lock().unwrap().clone() {
                                    Some(Value::Null) => {}
                                    Some(head) => result["head"] = head,
                                    None => result["head"] = sent.clone(),
                                }
                                result
                            };
                            if query.contains("push(") {
                                let push = answer(json!({ "revisionCount": 1 }), &input["newHead"]);
                                return axum::Json(json!({ "data": { "push": push } }));
                            }
                            create_counter.fetch_add(1, Ordering::SeqCst);
                            let created = answer(json!({ "id": doc_id }), &input["initialHead"]);
                            *shared = input.clone();
                            shared["head"] = shared["initialHead"].take();
                            axum::Json(json!({ "data": { "createDocument": created } }))
                        }
                    }),
                );
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                tx.send(listener.local_addr().unwrap()).unwrap();
                axum::serve(listener, app).await.unwrap();
            });
        });
        let addr = rx.recv().unwrap();
        MockServer {
            url: format!("http://{}", addr),
            hits,
            creates,
            wrong_head,
        }
    }

    fn return_head(&self, head: Option<Value>) {
        *self.wrong_head.lock().unwrap() = head;
    }

    fn creates(&self) -> usize {
        self.creates.load(Ordering::SeqCst)
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn remote_given_a_url_is_rejected() {
    let env = Env::new();
    let server = MockServer::start();
    let out = env.run(&["share", "doc.md", "--remote", &server.url]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("invalid remote name"), "{}", err);
    assert!(err.contains("--server <url>"), "{}", err);
    assert_eq!(server.hits(), 0);
    assert!(!env.remote_configured());
}

#[test]
fn remote_add_rejects_a_url_as_name() {
    let env = Env::new();
    let out = env.run(&[
        "remote",
        "doc.md",
        "add",
        "http://localhost:1234",
        "http://x",
    ]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("verso remote add <name> <url>"),
        "{}",
        stderr(&out)
    );
    assert!(!env.remote_configured());
}

#[test]
fn remote_infers_the_file_in_a_single_document_directory() {
    let env = Env::new();
    env.run_ok(&["remote", "add", "origin", "http://localhost:1234"]);
    assert!(env.remote_configured());
    let out = env.run_ok(&["remote", "list"]);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("http://localhost:1234"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    env.run_ok(&["remote", "remove", "origin"]);
    assert!(!env.remote_configured());
}

#[test]
fn remote_with_several_documents_asks_for_the_file() {
    let env = Env::new();
    env.run_ok(&["new", "other.md"]);
    let out = env.run(&["remote", "list"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("verso remote doc.md list"),
        "{}",
        stderr(&out)
    );
    let out = env.run(&["remote", "add", "origin", "http://localhost:1234"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("verso remote doc.md add <name> <url>"),
        "{}",
        stderr(&out)
    );
    env.run_ok(&["remote", "doc.md", "list"]);
}

#[test]
fn default_server_without_tty_or_yes_fails() {
    let env = Env::new();
    let out = env.run(&["share", "doc.md"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("https://vso.pub"), "{}", err);
    assert!(err.contains("--yes"), "{}", err);
    assert!(!env.remote_configured());
}

#[test]
fn server_flag_publishes_without_prompt() {
    let env = Env::new();
    let server = MockServer::start();
    let out = env.run_ok(&["share", "doc.md", "--server", &server.url]);
    assert_eq!(server.creates(), 1);
    let err = stderr(&out);
    assert!(
        err.contains(&format!("Server: {} (from --server)", server.url)),
        "{}",
        err
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("/d/mockdoc12345/doc"));
}

/// Sharing makes the email public, so also if it then isn't confirmed.
#[test]
fn first_share_shows_the_author_before_publishing() {
    let env = Env::new();
    let author = "Next commit as: Test <test@example.com> (from .verso.doc/config.toml)\n";
    let err = stderr(&env.run(&["share", "doc.md"]));
    let (before, _) = err.split_once("refusing to publish").unwrap();
    assert!(before.contains(author), "{err}");
    assert!(!err.contains("warning: "), "{err}");

    let server = MockServer::start();
    let share = ["share", "doc.md", "--server", &server.url];
    let mut cmd = env.verso(&share);
    cmd.env("VERSO_AUTHOR_EMAIL", "other@example.com");
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains(author), "{err}");
    assert!(err.contains("warning: the author saved in"), "{err}");
    assert!(err.contains("other@example.com"), "{err}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("test@example.com"), "{stdout}");

    // It is public by now.
    let err = stderr(&env.run(&share));
    assert!(!err.contains("Next commit as: "), "{err}");
}

#[test]
fn positional_url_publishes_without_prompt() {
    let env = Env::new();
    let server = MockServer::start();
    let out = env.run_ok(&["share", "doc.md", &server.url]);
    assert_eq!(server.creates(), 1);
    assert!(stderr(&out).contains("(from the URL argument)"));
}

#[test]
fn configured_remote_publishes_without_prompt() {
    let env = Env::new();
    let server = MockServer::start();
    env.run_ok(&["remote", "doc.md", "add", "origin", &server.url]);
    let out = env.run_ok(&["share", "doc.md"]);
    assert_eq!(server.creates(), 1);
    assert!(stderr(&out).contains("(from remote 'origin')"));
}

#[test]
fn verso_server_env_publishes_without_prompt() {
    let env = Env::new();
    let server = MockServer::start();
    let out = env
        .verso(&["share", "doc.md"])
        .env("VERSO_SERVER", &server.url)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(server.creates(), 1);
    assert!(stderr(&out).contains("(from VERSO_SERVER)"));
}

#[test]
fn quiet_suppresses_server_line() {
    let env = Env::new();
    let server = MockServer::start();
    let out = env.run_ok(&["--quiet", "share", "doc.md", "--server", &server.url]);
    assert_eq!(server.creates(), 1);
    // Only what must always be said, as this server has no owner keys.
    let err = stderr(&out);
    assert!(err.starts_with("warning: this server doesn't have owner keys"));
    assert_eq!(err.lines().count(), 1, "{err}");
}

#[test]
fn explicit_server_conflicting_with_shared_remote_fails() {
    let env = Env::new();
    let first = MockServer::start();
    env.run_ok(&["share", "doc.md", "--server", &first.url]);
    let other = MockServer::start();
    let out = env.run(&["share", "doc.md", "--server", &other.url]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("already shared on"),
        "{}",
        stderr(&out)
    );
    assert_eq!(other.hits(), 0);
}

#[test]
fn equivalent_server_spelling_on_shared_remote_pushes() {
    let env = Env::new();
    let server = MockServer::start();
    env.run_ok(&["share", "doc.md", "--server", &server.url]);
    // Same endpoint, different spelling: not a conflict. (The follow-up push
    // may fail against the mock; only the conflict check matters here.)
    let respelled = format!("{}/", server.url.replace("http://", "HTTP://"));
    let out = env.run(&["share", "doc.md", "--server", &respelled]);
    assert!(
        !stderr(&out).contains("already shared on"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn server_flag_resolves_a_named_server() {
    let env = Env::new();
    let server = MockServer::start();
    env.user_config(&format!("[servers]\nlocal = \"{}\"\n", server.url));
    let out = env.run_ok(&["share", "doc.md", "--server", "local"]);
    assert_eq!(server.creates(), 1);
    let err = stderr(&out);
    assert!(
        err.contains(&format!(
            "Server: {} (from --server, server 'local')",
            server.url
        )),
        "{}",
        err
    );
    let config = std::fs::read_to_string(env.work.join(".verso.doc/config.toml")).unwrap();
    assert!(config.contains(&server.url), "{}", config);
}

#[test]
fn positional_name_resolves_a_named_server() {
    let env = Env::new();
    let server = MockServer::start();
    env.user_config(&format!("[servers]\nlocal = \"{}\"\n", server.url));
    let out = env.run_ok(&["share", "doc.md", "local"]);
    assert_eq!(server.creates(), 1);
    assert!(stderr(&out).contains("(from the URL argument, server 'local')"));
}

#[test]
fn unknown_server_name_is_an_error() {
    let env = Env::new();
    let server = MockServer::start();
    env.user_config(&format!(
        "default_server = \"{}\"\n[servers]\nlocal = \"{}\"\n",
        server.url, server.url
    ));
    for args in [
        &["share", "doc.md", "--server", "staging", "--yes"][..],
        &["share", "doc.md", "staging", "--yes"][..],
    ] {
        let out = env.run(args);
        assert!(!out.status.success(), "{:?}", args);
        let err = stderr(&out);
        assert!(err.contains("unknown server 'staging'"), "{}", err);
        assert!(err.contains("local"), "{}", err);
    }
    assert_eq!(server.hits(), 0);
    assert!(!env.remote_configured());
}

#[test]
fn unknown_name_without_user_config_is_an_error() {
    let env = Env::new();
    let out = env.run(&["share", "doc.md", "--server", "local", "--yes"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("no servers are defined"),
        "{}",
        stderr(&out)
    );
    assert!(!env.remote_configured());
}

#[test]
fn default_server_overrides_builtin_and_still_needs_confirmation() {
    let env = Env::new();
    let server = MockServer::start();
    env.user_config(&format!(
        "default_server = \"local\"\n[servers]\nlocal = \"{}\"\n",
        server.url
    ));
    let out = env.run(&["share", "doc.md"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains(&server.url), "{}", err);
    assert!(!err.contains("vso.pub"), "{}", err);
    assert!(err.contains("--yes"), "{}", err);
    assert_eq!(server.hits(), 0);

    let out = env.run_ok(&["share", "doc.md", "--yes"]);
    assert_eq!(server.creates(), 1);
    assert!(
        stderr(&out).contains("(default_server in ~/.verso/config.toml, server 'local')"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn verso_server_env_beats_default_server() {
    let env = Env::new();
    let default = MockServer::start();
    let from_env = MockServer::start();
    env.user_config(&format!(
        "default_server = \"{}\"\n[servers]\nenvsrv = \"{}\"\n",
        default.url, from_env.url
    ));
    let out = env
        .verso(&["share", "doc.md"])
        .env("VERSO_SERVER", "envsrv")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(from_env.creates(), 1);
    assert_eq!(default.hits(), 0);
    assert!(stderr(&out).contains("(from VERSO_SERVER, server 'envsrv')"));
}

#[test]
fn remote_beats_verso_server_and_default_server() {
    let env = Env::new();
    let remote = MockServer::start();
    let other = MockServer::start();
    env.user_config(&format!("default_server = \"{}\"\n", other.url));
    env.run_ok(&["remote", "doc.md", "add", "origin", &remote.url]);
    let out = env
        .verso(&["share", "doc.md"])
        .env("VERSO_SERVER", &other.url)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(remote.creates(), 1);
    assert_eq!(other.hits(), 0);
}

#[test]
fn server_flag_beats_default_server() {
    let env = Env::new();
    let flag = MockServer::start();
    let default = MockServer::start();
    env.user_config(&format!("default_server = \"{}\"\n", default.url));
    let out = env
        .verso(&["share", "doc.md", "--server", &flag.url])
        .env("VERSO_SERVER", &default.url)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(flag.creates(), 1);
    assert_eq!(default.hits(), 0);
}

#[test]
fn malformed_user_config_is_an_error() {
    let env = Env::new();
    env.user_config("default_server = \n");
    let out = env.run(&["share", "doc.md", "--yes"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("invalid user config"),
        "{}",
        stderr(&out)
    );
    assert!(!env.remote_configured());
}

#[test]
fn unknown_verso_server_name_is_an_error() {
    let env = Env::new();
    let out = env
        .verso(&["share", "doc.md", "--yes"])
        .env("VERSO_SERVER", "staging")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(
        err.contains("VERSO_SERVER: unknown server 'staging'"),
        "{}",
        err
    );
    assert!(!env.remote_configured());
}

#[test]
fn positional_share_url_is_normalized_and_non_http_rejected() {
    let env = Env::new();
    let server = MockServer::start();
    let share_url = format!("{}/d/abc123/doc", server.url);
    let out = env.run_ok(&["share", "doc.md", &share_url]);
    assert_eq!(server.creates(), 1);
    assert!(
        stderr(&out).contains(&format!("Server: {} (from the URL argument)", server.url)),
        "{}",
        stderr(&out)
    );

    let env = Env::new();
    let out = env.run(&["share", "doc.md", "ftp://example.com"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("http:// or https://"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn share_rejects_an_invalid_doc_id_from_the_server() {
    for bad in ["a.b", "abcdefg\u{e9}", "d", ""] {
        let env = Env::new();
        let server = MockServer::with_doc_id(bad);
        let out = env.run(&["share", "doc.md", "--server", &server.url]);
        assert!(!out.status.success(), "{:?}", bad);
        let err = stderr(&out);
        assert!(err.contains("invalid document ID"), "{}", err);
        assert!(err.contains("created the document"), "{}", err);
        assert!(err.contains("would create another copy"), "{}", err);
        assert!(!env.remote_configured(), "{:?}", bad);
    }
}

#[test]
fn share_takes_only_the_server_from_a_link() {
    // The link's path, and so its document ID, isn't used (protocol §3.5).
    let env = Env::new();
    let server = MockServer::start();
    let link = format!("{}/base/d/a.b/doc", server.url);
    env.run_ok(&["share", "doc.md", &link]);
    assert_eq!(server.creates(), 1);
}

#[test]
fn share_and_remote_add_refuse_a_link_to_a_revision() {
    let env = Env::new();
    let server = MockServer::start();
    let link = format!("{}/d/abc123/doc?rev=0123456789abcdef", server.url);
    for args in [
        &["share", "doc.md", &link][..],
        &["remote", "doc.md", "add", "origin", &link][..],
    ] {
        let out = env.run(args);
        assert!(!out.status.success(), "{:?}", args);
        let err = stderr(&out);
        assert!(err.contains("contains a query string"), "{}", err);
        assert!(err.contains("drop the `?`"), "{}", err);
    }
    assert_eq!(server.hits(), 0);
    assert!(!env.remote_configured());
}

#[test]
fn push_and_pull_reject_a_link_with_an_invalid_doc_id() {
    let env = Env::new();
    let server = MockServer::start();
    let link = format!("{}/d/a.b/doc", server.url);
    for args in [&["push", "doc.md", &link][..], &["pull", &link][..]] {
        let out = env.run(args);
        assert!(!out.status.success(), "{:?}", args);
        let err = stderr(&out);
        assert!(err.contains("invalid document ID"), "{}", err);
    }
    assert_eq!(server.hits(), 0);
    assert!(!env.remote_configured());
}

#[test]
fn malformed_user_config_is_not_read_when_not_needed() {
    // An explicit URL or a configured remote never consults the user config.
    let env = Env::new();
    env.user_config("default_server = \n");
    let server = MockServer::start();
    env.run_ok(&["share", "doc.md", "--server", &server.url]);
    assert_eq!(server.creates(), 1);

    let env = Env::new();
    env.user_config("default_server = \n");
    let server = MockServer::start();
    env.run_ok(&["remote", "doc.md", "add", "origin", &server.url]);
    env.run_ok(&["share", "doc.md"]);
    assert_eq!(server.creates(), 1);

    // A name does need it.
    let out = env.run(&["share", "doc.md", "--server", "local", "--remote", "other"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("invalid user config"),
        "{}",
        stderr(&out)
    );
}

/// A remote with no doc_id names the remote and prints a command that
/// runs as written (here, against the mock server, it publishes).
#[test]
fn push_without_doc_id_names_the_remote_and_a_runnable_share() {
    let env = Env::new();
    let server = MockServer::start();
    env.run_ok(&["remote", "doc.md", "add", "work", &server.url]);

    let out = env.run(&["push", "doc.md", "work"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("remote 'work' has no doc_id"), "{}", err);
    let hint = format!(
        "run `verso share doc.md --remote=work` to create the document on {}",
        server.url
    );
    assert!(err.contains(&hint), "{}", err);
    assert_eq!(server.hits(), 0);

    env.run_ok(&["share", "doc.md", "--remote=work"]);
    assert_eq!(server.creates(), 1);
    let config = std::fs::read_to_string(env.work.join(".verso.doc/config.toml")).unwrap();
    assert!(config.contains("mockdoc12345"), "{}", config);
}

/// Pasting a document link into `remote add` records the server and
/// the doc_id separately.
#[test]
fn remote_add_accepts_a_document_url() {
    let env = Env::new();
    let out = env.run_ok(&[
        "remote",
        "doc.md",
        "add",
        "origin",
        "https://host/d/abc123/doc",
    ]);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("https://host (doc: abc123)"),
        "{:?}",
        out
    );
    let config = std::fs::read_to_string(env.work.join(".verso.doc/config.toml")).unwrap();
    assert!(config.contains("url = \"https://host\""), "{}", config);
    assert!(config.contains("doc_id = \"abc123\""), "{}", config);

    let out = env.run(&[
        "remote",
        "doc.md",
        "add",
        "other",
        "https://host/d/abc123",
        "--doc-id",
        "zzz",
    ]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("does not match"), "{}", stderr(&out));
    let config = std::fs::read_to_string(env.work.join(".verso.doc/config.toml")).unwrap();
    assert!(!config.contains("other"), "{}", config);
}

/// Whoever pulls a shared document gets its images, without a commit after
/// `verso new`.
#[test]
fn images_of_an_existing_file_are_shared_and_pulled() {
    let env = Env::new();
    let server = MockServer::start();
    let image = b"\x89PNG\0image";
    std::fs::create_dir(env.work.join("assets")).unwrap();
    let names = ["a.png", "b c.png", "d.png", "e.png"];
    for name in names {
        std::fs::write(env.work.join("assets").join(name), image).unwrap();
    }
    // Plain, percent-encoded, with a title and by reference.
    let text = "![a](assets/a.png) ![b](assets/b%20c.png) ![d](assets/d.png 'D') ![e]\n\n[e]: assets/e.png\n";
    std::fs::write(env.work.join("pics.md"), text).unwrap();
    env.run_ok(&["new", "pics.md"]);
    env.run_ok(&["share", "pics.md", "--server", &server.url]);

    // Another user, who has never seen the document.
    let other = tempfile::tempdir().unwrap();
    let link = format!("{}/d/mockdoc12345/pics", server.url);
    let out = env
        .verso(&["pull", &link])
        .env("HOME", other.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let pulled = other.path().join("verso");
    for name in names {
        let file = std::fs::read(pulled.join("assets").join(name));
        assert_eq!(file.unwrap(), image, "{name}");
    }

    let head_revision = |dir: &Path| {
        let store = Store::open_for_file(&dir.join("pics.md")).unwrap();
        let head = store.read_head().unwrap().unwrap();
        store.read_revision(&head).unwrap()
    };
    let (sent, received) = (head_revision(&env.work), head_revision(&pulled));
    assert_eq!(received.to_storage_format(), sent.to_storage_format());
    assert!(sent.parents.is_empty());
    assert_eq!(sent.assets.len(), names.len());
}

/// Sharing fills in the document ID of a configured remote, and changes
/// nothing else in the config.
#[test]
fn share_keeps_comments_and_unknown_settings() {
    let env = Env::new();
    let server = MockServer::start();
    let path = env.work.join(".verso.doc/config.toml");
    let text = format!(
        "{}\n[remotes]\n# Ours\norigin = {{ url = \"{}\", x-region = \"eu\" }} # main\n\n\
         # Team\n[x-team]\nowner = \"docs\"\n",
        std::fs::read_to_string(&path).unwrap(),
        server.url
    );
    std::fs::write(&path, &text).unwrap();
    env.run_ok(&["share", "doc.md", "--yes"]);
    let id = "x-region = \"eu\", doc_id = \"mockdoc12345\"";
    let expected = text.replace("x-region = \"eu\"", id);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
}

/// The answers to `createDocument` and `push` have to have the head that was
/// sent. The document exists after a `createDocument`, so its remote is kept.
#[test]
fn share_and_push_fail_if_the_server_returns_another_head() {
    // A server's answer can hold anything, also an escape sequence.
    for (wrong, returned) in [
        (json!("f00d\u{1b}[2J"), "head f00d\u{fffd}[2J"),
        (Value::Null, "no head"),
    ] {
        let env = Env::new();
        let head = Store::open_for_file(&env.work.join("doc.md"))
            .unwrap()
            .read_head()
            .unwrap()
            .unwrap();
        let server = MockServer::start();
        let returned = format!("the server returned {returned} instead of {head}");
        let fails = |args: &[&str]| {
            let out = env.run(args);
            let err = stderr(&out);
            assert!(!out.status.success(), "{args:?}: {err}");
            assert!(out.stdout.is_empty(), "{args:?}: {out:?}");
            assert!(err.contains(&returned), "{args:?}: {err}");
            for command in ["run `verso pull doc.md`", "run `verso push doc.md`"] {
                assert!(err.contains(command), "{args:?}: {err}");
            }
            err
        };

        server.return_head(Some(wrong));
        let err = fails(&["share", "doc.md", "--server", &server.url]);
        let url = format!("{}/d/mockdoc12345/doc", server.url);
        assert!(err.contains(&format!("{url} was created")), "{err}");
        let config = std::fs::read_to_string(env.work.join(".verso.doc/config.toml")).unwrap();
        assert!(config.contains(&server.url), "{config}");
        assert!(config.contains("mockdoc12345"), "{config}");

        // Sharing again pushes to that document.
        fails(&["share", "doc.md"]);
        fails(&["push", "doc.md"]);
        fails(&["push", "doc.md", &url]);
        assert_eq!(server.creates(), 1);

        server.return_head(None);
        for args in [&["share", "doc.md"][..], &["push", "doc.md"]] {
            let out = env.run_ok(args);
            assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{url}\n"));
        }
        assert_eq!(server.creates(), 1);
    }
}
