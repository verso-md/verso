//! End-to-end tests that a document can't make `verso` read a file its user
//! didn't choose to put in it, whoever wrote the document (spec §23.3, §23.9).

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use base64::Engine;
use serde_json::{json, Value};
use verso_core::objects::{compute_asset_hash, AssetEntry, Revision};
use verso_core::store::{Config, Store};

const SECRET: &str = "made-up private contents";

/// The home directories of two people, `alice` and `bob`.
struct Env(tempfile::TempDir);

impl Env {
    fn new() -> Self {
        let env = Env(tempfile::tempdir().unwrap());
        for person in ["alice", "bob"] {
            std::fs::create_dir(env.path(person)).unwrap();
        }
        env
    }

    fn path(&self, path: &str) -> PathBuf {
        self.0.path().join(path)
    }

    fn write(&self, path: &str, data: impl AsRef<[u8]>) {
        let path = self.path(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.path(path)).unwrap()
    }

    /// `verso` in the home directory of `person`, with the state directory there.
    fn verso(&self, person: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_verso"));
        cmd.args(args)
            .current_dir(self.path(person))
            .env("HOME", self.path(person))
            .env_remove("VERSO_HOME")
            .env("VERSO_DAEMON_PORT", "0")
            .env("VERSO_AUTHOR_NAME", person)
            .env("VERSO_AUTHOR_EMAIL", format!("{person}@example.com"))
            .env_remove("VERSO_AGENT")
            .env_remove("VERSO_SERVER")
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("NO_PROXY", "127.0.0.1");
        cmd
    }

    /// Run a command that must succeed, and return its stdout and stderr.
    fn ok(&self, person: &str, args: &[&str]) -> (String, String) {
        succeed(&mut self.verso(person, args))
    }

    fn store(&self, doc: &str) -> Store {
        Store::open_for_file(&self.path(doc)).unwrap()
    }

    fn set_assets_dirs(&self, doc: &str, dirs: &[&str]) {
        let store = self.store(doc);
        let mut config = store.read_config().unwrap();
        config.document.assets_dirs = Some(dirs.iter().map(|dir| dir.to_string()).collect());
        store.write_config(&config).unwrap();
    }
}

fn succeed(cmd: &mut Command) -> (String, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = cmd.output().unwrap();
    let stderr = String::from_utf8(stderr).unwrap();
    assert!(status.success(), "{cmd:?}: {stderr}");
    (String::from_utf8(stdout).unwrap(), stderr)
}

fn head(store: &Store) -> Revision {
    let head = store.read_head().unwrap().unwrap();
    store.read_revision(&head).unwrap()
}

fn paths(rev: &Revision) -> Vec<&str> {
    rev.assets.iter().map(|asset| asset.path.as_str()).collect()
}

/// Commit `text` with assets at `paths`, whatever they are, as a changed program
/// could.
fn forge(store: &Store, text: &str, paths: &[&str]) -> Revision {
    let content_hash = verso_core::canon::content_hash(text);
    store.store_object(&content_hash, text.as_bytes()).unwrap();
    let mut rev = head(store);
    rev.parents = vec![rev.rev_id.clone()];
    rev.content_hash = content_hash;
    let mut paths = paths.to_vec();
    paths.sort_unstable();
    let (hash, size) = compute_asset_hash(b"dummy");
    store.store_asset_blob(&hash, b"dummy").unwrap();
    let entry = |path: &&str| AssetEntry {
        path: path.to_string(),
        hash: hash.clone(),
        size,
    };
    rev.assets = paths.iter().map(entry).collect();
    rev.rev_id = Revision::compute_id(
        &rev.parents,
        &rev.contributor,
        rev.message.as_deref(),
        &rev.content_hash,
        &rev.assets,
    );
    store.store_revision(&rev).unwrap();
    store.write_head(&rev.rev_id).unwrap();
    std::fs::write(store.working_copy_path(), text).unwrap();
    rev
}

/// Whether the store has `SECRET` as a blob.
fn has_secret(store: &Store) -> bool {
    store.asset_blob_exists(&compute_asset_hash(SECRET.as_bytes()).0)
}

/// A sync server for one document, on a thread of its own.
struct MockServer {
    url: String,
    /// The document, with everything that was sent for it.
    doc: Arc<Mutex<Value>>,
}

impl MockServer {
    fn start() -> Self {
        let doc = Arc::new(Mutex::new(Value::Null));
        let shared = doc.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let answer = move |axum::Json(req): axum::Json<Value>| {
                let data = Self::answer(&mut shared.lock().unwrap(), &req);
                async move { axum::Json(json!({ "data": data })) }
            };
            let app = axum::Router::new().route("/graphql", axum::routing::post(answer));
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                tx.send(listener.local_addr().unwrap()).unwrap();
                axum::serve(listener, app).await.unwrap();
            });
        });
        let url = format!("http://{}", rx.recv().unwrap());
        MockServer { url, doc }
    }

    fn answer(doc: &mut Value, req: &Value) -> Value {
        let query = req["query"].as_str().unwrap();
        let input = &req["variables"]["input"];
        if query.contains("createDocument(") {
            *doc = input.clone();
            doc["head"] = doc["initialHead"].take();
            return json!({ "createDocument": { "id": "mockdoc12345", "head": doc["head"] } });
        }
        if query.contains("pull(") {
            return json!({ "pull": *doc });
        }
        if query.contains("push(") {
            for (key, sent) in input.as_object().unwrap() {
                if let (Some(all), Some(sent)) = (doc[key].as_array_mut(), sent.as_array()) {
                    all.extend(sent.iter().cloned());
                }
            }
            doc["head"] = input["newHead"].clone();
            return json!({ "push": { "head": doc["head"], "revisionCount": 1 } });
        }
        assert!(query.contains("document("), "{query}");
        json!({ "document": { "head": doc["head"] } })
    }

    fn link(&self) -> String {
        format!("{}/d/mockdoc12345/notes", self.url)
    }

    /// The contents of all assets that were sent.
    fn assets(&self) -> Vec<Vec<u8>> {
        let doc = self.doc.lock().unwrap();
        let blobs = doc["assetBlobs"].as_array().unwrap().iter();
        let decode = |blob: &Value| {
            let content = blob["content"].as_str().unwrap();
            let engine = base64::engine::general_purpose::STANDARD;
            engine.decode(content).unwrap()
        };
        blobs.map(decode).collect()
    }
}

/// Somebody else's revision names files that the user has. What the user has
/// there isn't recorded, and so not sent.
#[test]
fn a_pulled_revision_does_not_make_a_commit_read_private_files() {
    let env = Env::new();
    let server = MockServer::start();
    env.write("alice/notes.md", "# Notes\n");
    env.ok("alice", &["new", "notes.md"]);
    env.ok("alice", &["share", "notes.md", "--server", &server.url]);
    let private = [".ssh/id_test", ".verso/daemon.token", "private/film.mp4"];
    for path in private {
        env.write(&format!("alice/{path}"), SECRET);
    }
    env.write("alice/private/other.png", SECRET);

    env.ok("bob", &["pull", &server.link()]);
    let text = "# Notes\n\n![a](.ssh/id_test) ![b](.verso/daemon.token) \
                ![c](private/other.png) <video src=\"private/film.mp4\">\n";
    let forged = forge(&env.store("bob/verso/notes.md"), text, &private);
    env.ok("bob", &["push", "verso/notes.md"]);

    env.ok("alice", &["pull", "notes.md"]);
    let store = env.store("alice/notes.md");
    assert_eq!(head(&store).rev_id, forged.rev_id);

    env.write("alice/notes.md", format!("{text}\nMy edit.\n"));
    let (_, warnings) = env.ok("alice", &["commit", "notes.md", "-m", "edit"]);
    let committed = head(&store);
    assert_eq!(committed.parents, [forged.rev_id]);
    assert_eq!(committed.assets, forged.assets);
    assert!(!has_secret(&store));
    for (path, dir) in [(".ssh/id_test", ".ssh"), ("private/film.mp4", "private")] {
        let kept = format!("'{path}' differs from the last revision");
        let hint = format!("add \"{dir}\" to [document] assets_dirs");
        assert!(
            warnings.contains(&kept) && warnings.contains(&hint),
            "{warnings}"
        );
    }
    for warning in [
        "one of verso's own files: .verso/daemon.token",
        "image 'private/other.png' is not in a tracked assets directory",
    ] {
        assert!(warnings.contains(warning), "{warnings}");
    }
    let (status, _) = env.ok("alice", &["status", "notes.md"]);
    assert!(status.contains("Working copy: clean"), "{status}");

    env.ok("alice", &["push", "notes.md"]);
    assert_eq!(server.doc.lock().unwrap()["head"], *committed.rev_id);
    assert!(server.assets().iter().all(|asset| asset == b"dummy"));
    for path in private {
        assert_eq!(env.read(&format!("alice/{path}")), SECRET);
    }
}

/// Verso's own folders are never read or written, however they are spelled, also
/// if the user lists them in `assets_dirs`.
#[test]
fn assets_are_never_in_versos_own_folders() {
    let env = Env::new();
    let with_state = |args: &[&str]| {
        let mut cmd = env.verso("alice", args);
        cmd.env("VERSO_HOME", "state");
        cmd
    };
    let mut paths_in = vec![
        "state/daemon.token",
        "STATE/daemon.token",
        ".verso.other/secret",
        ".VERSO.other/secret",
        ".verſo.other/secret",
        "assets/.Verso-backup/secret",
    ];
    for path in ["state/daemon.token", ".verso.other/secret"] {
        env.write(&format!("alice/{path}"), SECRET);
    }
    env.write("alice/assets/.Verso-backup/secret", SECRET);
    env.write("alice/assets/a.png", "image");
    #[cfg(unix)]
    for (link, target) in [("to-store", "../.verso.other"), ("to-state", "../state")] {
        let link = env.path("alice/assets").join(link);
        std::os::unix::fs::symlink(target, link).unwrap();
    }
    paths_in.extend(["assets/to-store/secret", "assets/to-state/daemon.token"]);

    let images = paths_in.iter().map(|path| format!("![x]({path})\n"));
    let text = images.collect::<String>() + "![a](assets/a.png)\n";
    succeed(&mut with_state(&["new", "doc.md"]));
    let dirs = [
        "state",
        "STATE",
        ".verso.other",
        ".VERSO.other",
        ".verſo.other",
        "assets",
    ];
    env.set_assets_dirs("alice/doc.md", &dirs);
    env.write("alice/doc.md", &text);
    let (_, warnings) = succeed(&mut with_state(&["commit", "doc.md"]));
    let store = env.store("alice/doc.md");
    assert_eq!(paths(&head(&store)), ["assets/a.png"], "{warnings}");
    assert!(!has_secret(&store));
    assert!(
        warnings.contains("one of verso's own files: state/daemon.token"),
        "{warnings}"
    );
    let (status, _) = succeed(&mut with_state(&["status", "doc.md"]));
    assert!(status.contains("Working copy: clean"), "{status}");

    // Nor written, by the same rule.
    forge(&store, "![x](state/config.toml)\n", &["state/config.toml"]);
    succeed(&mut with_state(&["pack", "doc.md"]));
    env.write("bob/state/daemon.token", SECRET);
    std::fs::rename(env.path("alice/doc.verso"), env.path("bob/doc.verso")).unwrap();
    let mut unpack = env.verso("bob", &["unpack", "doc.verso"]);
    let out = unpack.env("VERSO_HOME", "state").output().unwrap();
    assert!(!out.status.success());
    assert!(!env.path("bob/state/config.toml").exists());
}

/// A bundle's `assets_dirs` doesn't say which files of the recipient a commit
/// may read.
#[test]
fn a_bundle_does_not_choose_the_assets_directories() {
    let env = Env::new();
    env.write("alice/doc.md", "![a](images/a.png)\n");
    env.write("alice/images/a.png", "image");
    env.ok("alice", &["new", "doc.md"]);
    env.set_assets_dirs("alice/doc.md", &["assets", "images"]);
    env.ok("alice", &["commit", "doc.md"]);
    env.ok("alice", &["pack", "doc.md", "--output", "../bob/doc.verso"]);

    let dirs = || {
        let config: Config = toml::from_str(&env.read("bob/.verso.doc/config.toml")).unwrap();
        config.document.resolve_assets_dirs().unwrap()
    };
    let (_, notes) = env.ok("bob", &["unpack", "doc.verso"]);
    assert_eq!(dirs(), ["assets"]);
    assert!(
        notes.contains("files from \"images\", add it to"),
        "{notes}"
    );
    assert_eq!(env.read("bob/images/a.png"), "image");

    env.write("bob/images/a.png", SECRET);
    env.write("bob/doc.md", "![a](images/a.png)\n\nMore.\n");
    env.ok("bob", &["commit", "doc.md"]);
    let store = env.store("bob/doc.md");
    assert_eq!(paths(&head(&store)), ["images/a.png"]);
    assert!(!has_secret(&store));

    // The user's own stay when the store is replaced.
    env.set_assets_dirs("bob/doc.md", &["images", "media"]);
    let (_, notes) = env.ok("bob", &["unpack", "doc.verso", "--force"]);
    assert_eq!(dirs(), ["images", "media"]);
    assert!(notes.contains("files from \"assets\", add it"), "{notes}");
}

/// Two people who both change and add images in the default directory.
#[test]
fn images_in_the_assets_directory_go_both_ways() {
    let env = Env::new();
    let server = MockServer::start();
    env.write("alice/notes.md", "![a](assets/a.png)\n");
    env.write("alice/assets/a.png", "a 1");
    env.ok("alice", &["new", "notes.md"]);
    env.ok("alice", &["share", "notes.md", "--server", &server.url]);

    env.ok("bob", &["pull", &server.link()]);
    assert_eq!(env.read("bob/verso/assets/a.png"), "a 1");
    env.write("bob/verso/assets/a.png", "a 2");
    env.write("bob/verso/assets/b.png", "b 1");
    let text = "![a](assets/a.png)\n![b](assets/b.png)\n";
    env.write("bob/verso/notes.md", text);
    let (status, _) = env.ok("bob", &["status", "verso/notes.md"]);
    assert!(
        status.contains("Assets: 1 new, 1 modified, 0 de-referenced"),
        "{status}"
    );
    let (_, warnings) = env.ok("bob", &["commit", "verso/notes.md"]);
    assert_eq!(warnings, "");
    env.ok("bob", &["push", "verso/notes.md"]);

    env.ok("alice", &["pull", "notes.md"]);
    assert_eq!(env.read("alice/assets/a.png"), "a 2");
    assert_eq!(env.read("alice/assets/b.png"), "b 1");
    env.write("alice/assets/b.png", "b 2");
    let (_, warnings) = env.ok("alice", &["commit", "notes.md"]);
    assert_eq!(warnings, "");
    env.ok("alice", &["push", "notes.md"]);

    env.ok("bob", &["pull", "verso/notes.md"]);
    assert_eq!(env.read("bob/verso/assets/b.png"), "b 2");
    let (alice, bob) = (env.store("alice/notes.md"), env.store("bob/verso/notes.md"));
    assert_eq!(
        head(&alice).to_storage_format(),
        head(&bob).to_storage_format()
    );
}
