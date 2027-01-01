//! End-to-end tests that a document can't make `verso` read a file its user
//! didn't choose to put in it, or write one that isn't an image or other media,
//! whoever wrote the document (spec §23.3, §23.9).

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
    forge_with(store, text, paths, b"dummy")
}

/// [`forge`], with `data` as the contents of the assets.
fn forge_with(store: &Store, text: &str, paths: &[&str], data: &[u8]) -> Revision {
    let content_hash = verso_core::canon::content_hash(text);
    store.store_object(&content_hash, text.as_bytes()).unwrap();
    let mut rev = head(store);
    rev.parents = vec![rev.rev_id.clone()];
    rev.content_hash = content_hash;
    let mut paths = paths.to_vec();
    paths.sort_unstable();
    let (hash, size) = compute_asset_hash(data);
    store.store_asset_blob(&hash, data).unwrap();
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
        if query.contains("capabilities") {
            // A server without owner keys (see owner_keys.rs).
            return json!({});
        }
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
    // Nobody should be told to share a hidden folder.
    assert!(!warnings.contains("add \".ssh\""), "{warnings}");
    for warning in [
        "'.ssh/id_test' is hidden, or in a hidden folder, so",
        "'private/film.mp4' differs from the last revision",
        "add \"private\" to [document] assets_dirs",
        "one of verso's own files: .verso/daemon.token",
        "image 'private/other.png' is not in a tracked assets directory",
    ] {
        assert!(warnings.contains(warning), "{warnings}");
    }
    let (status, _) = env.ok("alice", &["status", "notes.md"]);
    assert!(
        status.contains("Working copy: nothing to commit, but"),
        "{status}"
    );
    assert!(
        status.contains("  not recorded: private/film.mp4\n"),
        "{status}"
    );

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
    let paths = ["state/config.toml", "state/a.png", "assets/a.png"];
    forge(&store, "![x](state/config.toml)\n", &paths);
    succeed(&mut with_state(&["pack", "doc.md"]));
    env.write("bob/state/daemon.token", SECRET);
    std::fs::rename(env.path("alice/doc.verso"), env.path("bob/doc.verso")).unwrap();
    let mut unpack = env.verso("bob", &["unpack", "doc.verso"]);
    let (_, warnings) = succeed(unpack.env("VERSO_HOME", "state"));
    assert!(warnings.contains("own files: state/a.png"), "{warnings}");
    assert!(!env.path("bob/state/config.toml").exists());
    assert!(!env.path("bob/state/a.png").exists());
    assert_eq!(env.read("bob/assets/a.png"), "dummy");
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

/// Paths that a program may run or read, or that a file system may take for one.
const UNWANTED: [&str; 9] = [
    ".zdir/.zshenv",
    ".zshenv",
    ".vscode/a.png",
    "\u{200d}.config/a.png",
    "Library/LaunchAgents/x.plist",
    "assets/.a.png",
    "assets/run.png.sh",
    "assets/run.sh. ",
    "assets/x.png\u{200d}",
];

/// Whether `warnings` says of each unwanted file that it isn't written.
fn assert_all_named(warnings: &str) {
    for path in UNWANTED {
        let named = warnings.lines().any(|line| {
            line.starts_with("warning: asset file not restored, because")
                && line.ends_with(&format!(": {path}"))
        });
        assert!(named, "{path}: {warnings}");
    }
}

/// Somebody else's revision has files that aren't media. They aren't written,
/// neither as new files nor over ones with known contents, but nothing is lost.
#[test]
fn a_pull_writes_only_media_files() {
    let env = Env::new();
    let server = MockServer::start();
    env.write("alice/notes.md", "# Notes\n");
    env.ok("alice", &["new", "notes.md"]);
    env.ok("alice", &["share", "notes.md", "--server", &server.url]);
    env.ok("bob", &["pull", &server.link()]);
    let bobs = env.store("bob/verso/notes.md");
    let images = ["assets/a.png", "images/B.JPG", "c.mp4"];
    let all = [&UNWANTED[..], &images].concat();
    let shown = all.iter().map(|path| {
        // As a browser needs them.
        let path = path.replace(' ', "%20").replace('\u{200d}', "%E2%80%8D");
        format!("![x]({path})\n")
    });
    let text = "# Notes\n\n".to_string() + &shown.collect::<String>();

    // One that everybody has, and that the first revision has as it is.
    env.write("alice/.zshenv", "known");
    forge_with(&bobs, &text, &all, b"known");
    env.ok("bob", &["push", "verso/notes.md"]);
    let (_, warnings) = env.ok("alice", &["pull", "notes.md"]);
    assert!(!warnings.contains(": .zshenv\n"), "it is there: {warnings}");
    for path in images {
        assert_eq!(env.read(&format!("alice/{path}")), "known");
    }

    let forged = forge_with(&bobs, &text, &all, b"changed");
    env.ok("bob", &["push", "verso/notes.md"]);
    let (_, warnings) = env.ok("alice", &["pull", "notes.md"]);
    assert_all_named(&warnings);
    for path in images {
        assert_eq!(env.read(&format!("alice/{path}")), "changed");
    }
    assert_eq!(env.read("alice/.zshenv"), "known");
    for path in UNWANTED.iter().filter(|path| **path != ".zshenv") {
        assert!(!env.path(&format!("alice/{path}")).exists(), "{path}");
    }

    // The revision is as it was, and so are the entries in the next one.
    let store = env.store("alice/notes.md");
    assert_eq!(head(&store).to_storage_format(), forged.to_storage_format());
    assert!(store.asset_blob_exists(&forged.assets[0].hash));
    let (status, _) = env.ok("alice", &["status", "notes.md"]);
    assert!(status.contains("  not recorded: .zshenv\n"), "{status}");
    env.write("alice/notes.md", text + "\nMore.\n");
    env.ok("alice", &["commit", "notes.md"]);
    assert_eq!(head(&store).assets, forged.assets);
    env.ok("alice", &["push", "notes.md"]);

    let args = ["show", "notes.md", &forged.rev_id, "--assets", "--out", "o"];
    let (_, warnings) = env.ok("alice", &args);
    assert!(warnings.contains("a hidden folder: .zshenv"), "{warnings}");
    assert_eq!(env.read("alice/o/c.mp4"), "changed");
    assert!(!env.path("alice/o/.zshenv").exists());
    assert!(!env.path("alice/o/Library").exists());
}

/// The same for a bundle.
#[test]
fn unpacking_writes_only_media_files() {
    let env = Env::new();
    env.write("bob/doc.md", "# Doc\n");
    env.ok("bob", &["new", "doc.md"]);
    let all = [&UNWANTED[..], &["assets/a.png", "images/b.svg"]].concat();
    let forged = forge(&env.store("bob/doc.md"), "# Doc\n", &all);
    env.ok("bob", &["pack", "doc.md", "--output", "../alice/doc.verso"]);

    env.write("alice/.zshenv", "mine");
    let (_, warnings) = env.ok("alice", &["unpack", "doc.verso"]);
    assert_all_named(&warnings);
    assert_eq!(env.read("alice/assets/a.png"), "dummy");
    assert_eq!(env.read("alice/images/b.svg"), "dummy");
    assert_eq!(env.read("alice/.zshenv"), "mine");
    for path in UNWANTED.iter().filter(|path| **path != ".zshenv") {
        assert!(!env.path(&format!("alice/{path}")).exists(), "{path}");
    }
    let store = env.store("alice/doc.md");
    assert_eq!(head(&store).rev_id, forged.rev_id);
    env.ok("alice", &["pack", "doc.md", "--output", "again.verso"]);
}

/// A file that others don't get is recorded, with a warning. Somebody who has an
/// earlier version of it doesn't bring that back with their next commit.
#[test]
fn a_file_that_others_do_not_get_is_recorded() {
    let env = Env::new();
    let server = MockServer::start();
    env.write("alice/notes.md", "![a](assets/a.pdf)\n");
    env.write("alice/assets/a.pdf", "v1");
    let expected = "'assets/a.pdf' is recorded, but verso won't write the file for others";
    let (_, warnings) = env.ok("alice", &["new", "notes.md"]);
    assert!(warnings.contains(expected), "{warnings}");
    env.ok("alice", &["share", "notes.md", "--server", &server.url]);
    env.ok("bob", &["pull", &server.link()]);
    env.write("bob/verso/assets/a.pdf", "v1");

    env.write("alice/notes.md", "![a](assets/a.pdf)\n\nMore.\n");
    let (_, warnings) = env.ok("alice", &["commit", "notes.md"]);
    assert_eq!(warnings, "", "the file didn't change");
    env.write("alice/assets/a.pdf", "v2");
    let (_, warnings) = env.ok("alice", &["commit", "notes.md"]);
    assert!(warnings.contains(expected), "{warnings}");
    let latest = head(&env.store("alice/notes.md"));
    env.ok("alice", &["push", "notes.md"]);

    env.ok("bob", &["pull", "verso/notes.md"]);
    // It is known from the history, and not from the blobs.
    env.ok("bob", &["gc", "verso/notes.md", "--assets", "-y"]);
    let (status, _) = env.ok("bob", &["status", "verso/notes.md"]);
    assert!(
        status.contains("Working copy: nothing to commit, but"),
        "{status}"
    );
    assert!(
        status.contains("  not recorded: assets/a.pdf\n"),
        "{status}"
    );
    env.write("bob/verso/notes.md", "![a](assets/a.pdf)\n\nEven more.\n");
    let (_, warnings) = env.ok("bob", &["commit", "verso/notes.md"]);
    assert!(warnings.contains("an earlier revision"), "{warnings}");
    assert!(warnings.contains("under another name"), "{warnings}");
    let bobs = env.store("bob/verso/notes.md");
    assert_eq!(head(&bobs).assets, latest.assets);
    // A change of their own counts.
    env.write("bob/verso/assets/a.pdf", "v3");
    env.ok("bob", &["commit", "verso/notes.md"]);
    assert_eq!(head(&bobs).assets[0].hash, compute_asset_hash(b"v3").0);
}

/// Two people who both change and add images, in the default directory and another.
#[test]
fn images_in_the_assets_directories_go_both_ways() {
    let env = Env::new();
    let server = MockServer::start();
    env.write("alice/notes.md", "![a](assets/a.png) ![c](images/c.png)\n");
    env.write("alice/assets/a.png", "a 1");
    env.write("alice/images/c.png", "c 1");
    env.ok("alice", &["new", "notes.md"]);
    env.set_assets_dirs("alice/notes.md", &["assets", "images"]);
    let (_, warnings) = env.ok("alice", &["commit", "notes.md"]);
    assert_eq!(warnings, "");
    env.ok("alice", &["share", "notes.md", "--server", &server.url]);

    env.ok("bob", &["pull", &server.link()]);
    assert_eq!(env.read("bob/verso/assets/a.png"), "a 1");
    assert_eq!(env.read("bob/verso/images/c.png"), "c 1");
    env.set_assets_dirs("bob/verso/notes.md", &["assets", "images"]);
    env.write("bob/verso/assets/a.png", "a 2");
    env.write("bob/verso/images/c.png", "c 2");
    env.write("bob/verso/assets/b.png", "b 1");
    let text = "![a](assets/a.png) ![c](images/c.png)\n![b](assets/b.png)\n";
    env.write("bob/verso/notes.md", text);
    let (status, _) = env.ok("bob", &["status", "verso/notes.md"]);
    assert!(
        status.contains("Assets: 1 new, 2 modified, 0 de-referenced"),
        "{status}"
    );
    let (_, warnings) = env.ok("bob", &["commit", "verso/notes.md"]);
    assert_eq!(warnings, "");
    env.ok("bob", &["push", "verso/notes.md"]);

    env.ok("alice", &["pull", "notes.md"]);
    assert_eq!(env.read("alice/assets/a.png"), "a 2");
    assert_eq!(env.read("alice/assets/b.png"), "b 1");
    assert_eq!(env.read("alice/images/c.png"), "c 2");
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

/// Contents that the store has for another reason are a change like any other.
#[test]
fn a_change_to_contents_that_are_known_is_recorded() {
    let env = Env::new();
    env.write("alice/doc.md", "![a](assets/a.pdf) ![b](assets/b.pdf)\n");
    env.write("alice/assets/a.pdf", "a");
    env.write("alice/assets/b.pdf", "b");
    env.ok("alice", &["new", "doc.md"]);
    let store = env.store("alice/doc.md");

    // Those of another file, and those of a commit that failed.
    let hash = compute_asset_hash(b"new").0;
    store.store_asset_blob(&hash, b"new").unwrap();
    for data in ["a", "new"] {
        env.write("alice/assets/b.pdf", data);
        let (status, _) = env.ok("alice", &["status", "doc.md"]);
        assert!(status.contains("  modified: assets/b.pdf\n"), "{status}");
        env.ok("alice", &["commit", "doc.md"]);
        let recorded = &head(&store).assets[1].hash;
        assert_eq!(*recorded, compute_asset_hash(data.as_bytes()).0);
    }
}

/// A file in the user's own assets directory that is hidden there stays out, unless
/// `assets_dirs` names the hidden folder.
#[test]
fn hidden_files_are_not_recorded() {
    let env = Env::new();
    let text = "![a](assets/.a.png) ![b](assets/.b/b.png) ![c](.c/c.png) ![d](.c/.d.png)\n";
    env.write("alice/doc.md", "# Doc\n");
    env.ok("alice", &["new", "doc.md"]);
    env.set_assets_dirs("alice/doc.md", &["assets", "./.c/"]);
    let hidden = ["assets/.a.png", "assets/.b/b.png", ".c/.d.png"];
    for path in hidden.iter().chain(&[".c/c.png"]) {
        env.write(&format!("alice/{path}"), SECRET);
    }
    env.write("alice/doc.md", text);
    let (_, warnings) = env.ok("alice", &["commit", "doc.md"]);
    let store = env.store("alice/doc.md");
    assert_eq!(paths(&head(&store)), [".c/c.png"]);
    let (status, _) = env.ok("alice", &["status", "doc.md"]);
    assert!(status.contains("0 new, 0 modified"), "{status}");
    for path in hidden {
        assert!(
            warnings.contains(&format!("'{path}' is hidden")),
            "{warnings}"
        );
        let line = format!("  not recorded: {path}\n");
        assert!(status.contains(&line), "{status}");
    }

    // What HEAD has stays.
    let forged = forge(&store, text, &hidden);
    env.write("alice/doc.md", format!("{text}\nMore.\n"));
    env.set_assets_dirs("alice/doc.md", &["assets"]);
    env.ok("alice", &["commit", "doc.md"]);
    assert_eq!(head(&store).assets, forged.assets);
}

/// A document of someone else can name files that the user may not read. They don't
/// get in the way of anything, and a file isn't read if its size shows that it
/// differs.
#[cfg(unix)]
#[test]
fn an_unreadable_file_that_only_head_names_blocks_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    env.write("alice/doc.md", "# Doc\n");
    env.ok("alice", &["new", "doc.md"]);
    let store = env.store("alice/doc.md");
    let text = "![a](x/long.png) ![b](x/same.png)\n";
    let forged = forge(&store, text, &["x/long.png", "x/same.png"]);
    env.write("alice/x/long.png", SECRET);
    env.write("alice/x/same.png", "DUMMY");
    env.write("alice/assets/own.png", "own");
    let set_mode = |path: &str, mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(env.path(path), mode).unwrap();
    };
    for path in ["x/long.png", "x/same.png", "assets/own.png"] {
        set_mode(&format!("alice/{path}"), 0);
    }

    let (status, _) = env.ok("alice", &["status", "doc.md"]);
    assert!(status.contains("  not recorded: x/long.png\n"), "{status}");
    assert!(!status.contains("x/same.png"), "{status}");
    env.write("alice/doc.md", format!("{text}\nMore.\n"));
    let (_, warnings) = env.ok("alice", &["commit", "doc.md"]);
    assert!(warnings.contains("'x/long.png' differs"), "{warnings}");
    assert_eq!(head(&store).assets, forged.assets);

    // The user's own are not left out in silence.
    env.write("alice/doc.md", format!("{text}\n![c](assets/own.png)\n"));
    let output = env.verso("alice", &["commit", "doc.md"]).output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("failed to read asset: assets/own.png"),
        "{stderr}"
    );
}

/// Paths that no file can have. The others are written.
#[test]
fn one_impossible_path_does_not_stop_the_others() {
    let env = Env::new();
    let server = MockServer::start();
    env.write("alice/notes.md", "# Notes\n");
    env.ok("alice", &["new", "notes.md"]);
    env.ok("alice", &["share", "notes.md", "--server", &server.url]);
    env.ok("bob", &["pull", &server.link()]);
    let long = format!("{}.png", "x".repeat(300));
    let bad = ["a.png/b.png", "notes.md/x.png", &long];
    let all = [&bad[..], &["a.png", "zz/y.png"]].concat();
    forge(&env.store("bob/verso/notes.md"), "# Notes 2\n", &all);
    env.ok("bob", &["push", "verso/notes.md"]);
    let pack = [
        "pack",
        "verso/notes.md",
        "--output",
        "../alice/new/notes.verso",
    ];
    std::fs::create_dir(env.path("alice/new")).unwrap();
    env.ok("bob", &pack);

    for (args, dir) in [
        (["pull", "notes.md"], "alice"),
        (["unpack", "new/notes.verso"], "alice/new"),
    ] {
        let (_, warnings) = env.ok("alice", &args);
        for path in bad {
            let warning = format!("asset file not restored: {path}: ");
            assert!(warnings.contains(&warning), "{path}: {warnings}");
        }
        assert_eq!(env.read(&format!("{dir}/a.png")), "dummy");
        assert_eq!(env.read(&format!("{dir}/zz/y.png")), "dummy");
        assert_eq!(env.read(&format!("{dir}/notes.md")), "# Notes 2\n");
    }
}

/// A folder from someone else can have a link in the place of the document. Nothing
/// is written through it, unless it leads to a file that holds the document.
#[cfg(unix)]
#[test]
fn a_document_link_does_not_lead_to_another_file() {
    let env = Env::new();
    let server = MockServer::start();
    env.write("bob/notes.md", "# Notes\n");
    env.ok("bob", &["new", "notes.md"]);
    env.ok("bob", &["share", "notes.md", "--server", &server.url]);
    env.ok("alice", &["pull", &server.link()]);
    env.write("bob/notes.md", "echo owned\n");
    env.ok("bob", &["commit", "notes.md"]);
    env.ok("bob", &["push", "notes.md"]);
    std::fs::create_dir(env.path("alice/new")).unwrap();
    for dir in ["verso", "new"] {
        let bundle = format!("../alice/{dir}/notes.verso");
        env.ok("bob", &["pack", "notes.md", "--output", &bundle]);
    }
    let link = |doc: &str, target: &str| {
        let _ = std::fs::remove_file(env.path(doc));
        std::os::unix::fs::symlink(target, env.path(doc)).unwrap();
    };
    let objects = || {
        let dir = env.path("alice/verso/.verso.notes/objects");
        std::fs::read_dir(dir).unwrap().count()
    };
    let assert_refused = |args: &[&str]| {
        let before = objects();
        let output = env.verso("alice", args).output().unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success(), "{args:?}: {stderr}");
        assert!(stderr.contains("is a symbolic link to"), "{stderr}");
        assert_eq!(objects(), before, "{args:?}");
    };

    let commit = ["commit", "verso/notes.md"];
    let merge = ["merge", "verso/notes.md", "--from", "new/notes.verso"];
    let pull = ["pull", "verso/notes.md"];
    link("alice/verso/notes.md", "../.zshenv");
    link("alice/new/notes.md", "../.zshenv");
    link("alice/new/other.md", "../.zshenv");
    assert_refused(&pull);
    assert_refused(&merge);
    assert_refused(&["unpack", "verso/notes.verso", "--force"]);
    assert_refused(&["unpack", "new/notes.verso"]);
    assert_refused(&["new", "new/other.md"]);
    assert!(env.path(".zshenv").symlink_metadata().is_err());
    assert!(env.path("alice/.zshenv").symlink_metadata().is_err());
    assert!(!env.path("alice/new/.verso.notes").exists());
    assert!(!env.path("alice/new/.verso.other").exists());

    // There, and it may even have the document's text.
    for text in ["", "mine\n", "# Notes\n", "\n# Notes\n"] {
        env.write("alice/.zshenv", text);
        for args in [&pull[..], &commit, &merge, &["new", "new/other.md"]] {
            assert_refused(args);
        }
        assert_eq!(env.read("alice/.zshenv"), text);
    }
    assert!(!env.path("alice/new/.verso.other").exists());
    env.write("alice/.zshenv", "[x](#hushed)\n");
    let output = env.verso("alice", &["validate", "verso/notes.md"]).output();
    let output = String::from_utf8(output.unwrap().stdout).unwrap();
    assert!(output.contains("is a symbolic link to"), "{output}");
    assert!(!output.contains("hushed"), "{output}");
    // By its link, a document is read without the search index.
    let (found, warnings) = env.ok("alice", &["search", &server.link()]);
    assert!(found.contains("notes.md"), "{found}");
    assert!(!found.contains("hushed"), "{found}");
    assert!(warnings.contains("could not read"), "{warnings}");

    env.write("alice/.dotfiles/elsewhere.md", "# Notes\n");
    link("alice/verso/notes.md", "../.dotfiles/elsewhere.md");
    env.ok("alice", &pull);
    assert_eq!(env.read("alice/.dotfiles/elsewhere.md"), "echo owned\n");
    env.write("alice/.dotfiles/elsewhere.md", "mine\n");
    env.ok("alice", &commit);
    env.ok("alice", &["unpack", "verso/notes.verso", "--force"]);
    assert!(env.path("alice/verso/notes.md").is_symlink());
}

/// Nor is an asset written through a link in the directory given for it.
#[cfg(unix)]
#[test]
fn extracting_assets_does_not_follow_a_link() {
    let env = Env::new();
    env.write("alice/doc.md", "![a](assets/a.png) ![b](assets/b.png)\n");
    env.write("alice/assets/a.png", "a");
    env.write("alice/assets/b.png", "b");
    env.ok("alice", &["new", "doc.md"]);
    let id = head(&env.store("alice/doc.md")).rev_id;
    env.write("alice/mine", "mine");
    std::fs::create_dir_all(env.path("alice/out/assets")).unwrap();
    std::os::unix::fs::symlink("../../mine", env.path("alice/out/assets/a.png")).unwrap();
    let args = ["show", "doc.md", &id, "--assets", "--out", "out"];
    let (_, warnings) = env.ok("alice", &args);
    assert!(warnings.contains("a symbolic link"), "{warnings}");
    assert_eq!(env.read("alice/mine"), "mine");
    assert_eq!(env.read("alice/out/assets/b.png"), "b");
}

/// Nor can a file or folder of the store be a link: nothing is written or read
/// through it, whatever the command.
#[cfg(unix)]
#[test]
fn a_store_with_links_is_refused() {
    let env = Env::new();
    let server = MockServer::start();
    env.write("bob/notes.md", "# Notes\n");
    env.ok("bob", &["new", "notes.md"]);
    env.ok("bob", &["share", "notes.md", "--server", &server.url]);
    env.ok("alice", &["pull", &server.link()]);
    env.ok(
        "bob",
        &["comment", "notes.md", "add", "$(owned)", "--line", "1"],
    );
    env.write("bob/notes.md", "# Notes\n\nMore.\n");
    env.ok("bob", &["commit", "notes.md"]);
    env.ok("bob", &["push", "notes.md"]);
    let bundle = "../alice/verso/notes.verso";
    env.ok("bob", &["pack", "notes.md", "--output", bundle]);
    env.write("alice/verso/other.md", "# Notes too\n");
    env.ok("alice", &["new", "verso/other.md"]);
    let doc = "verso/notes.md";

    let names = [
        "",
        "HEAD",
        "Revisions",
        "asset-blobs",
        "comments.jsonl",
        "config.toml",
        "contributors.jsonl",
        "lock",
        "objects",
    ];
    for name in names {
        for dangles in [false, true] {
            let path = env.path("alice/verso/.verso.notes").join(name);
            // Without the slash at the end, which would follow the link.
            let path: PathBuf = path.components().collect();
            let (kept, target) = (env.path("alice/kept"), env.path("alice/.zshenv"));
            let existed = path.exists();
            if existed {
                std::fs::rename(&path, &kept).unwrap();
            }
            if existed && !dangles {
                let copy = Command::new("cp").arg("-R").args([&kept, &target]).status();
                assert!(copy.unwrap().success());
            }
            std::os::unix::fs::symlink(&target, &path).unwrap();

            // Without its folder, there is no document.
            let is_found = !(name.is_empty() && dangles);
            let existed_before = target.exists();
            for args in [
                &["pull", doc][..],
                &["status", doc],
                &["commit", doc],
                &["comment", doc, "add", "x", "--line", "1"],
                &["log", doc],
                &["migrate", doc],
                &["pack", doc],
                &["unpack", "verso/notes.verso", "--force"],
            ] {
                let output = env.verso("alice", args).output().unwrap();
                let stderr = String::from_utf8(output.stderr).unwrap();
                assert!(!output.status.success(), "{name} {args:?}: {stderr}");
                let file = [".verso.notes", name].join("/");
                let expected = format!("{:?} is a symbolic link", file.trim_end_matches('/'));
                let is_said = stderr.contains(&expected);
                assert!(is_said || !is_found, "{name} {args:?}: {stderr}");
            }
            // The other documents are still found.
            for args in [
                &["search", "notes", "--dir", "verso"][..],
                &["search", "notes"],
            ] {
                let (found, _) = env.ok("alice", args);
                assert!(found.contains("other.md"), "{name}: {found}");
            }
            assert_eq!(target.exists(), existed_before, "{name}");
            if target.is_file() {
                assert_eq!(
                    std::fs::read(&target).unwrap(),
                    std::fs::read(&kept).unwrap()
                );
            }

            std::fs::remove_file(&path).unwrap();
            if target.is_dir() {
                std::fs::remove_dir_all(&target).unwrap();
            } else if target.exists() {
                std::fs::remove_file(&target).unwrap();
            }
            if existed {
                std::fs::rename(&kept, &path).unwrap();
            }
        }
    }

    // A folder above it can be one.
    std::os::unix::fs::symlink("verso", env.path("alice/link")).unwrap();
    env.ok("alice", &["pull", "link/notes.md"]);
    assert_eq!(env.read("alice/verso/notes.md"), "# Notes\n\nMore.\n");
}

/// The files that a store has by hash are only read if they are what the hash says,
/// and none is outside the store.
#[cfg(unix)]
#[test]
fn a_store_does_not_lead_to_other_files_by_hash() {
    let env = Env::new();
    env.write("alice/secret", SECRET);
    for (is_blob, target) in [(false, "secret"), (true, "secret"), (false, "same")] {
        env.write("alice/doc/notes.md", "![a](assets/a.png)\n");
        env.write("alice/doc/assets/a.png", "image");
        env.ok("alice", &["new", "doc/notes.md"]);
        let store = env.store("alice/doc/notes.md");
        let rev = head(&store);
        let (dir, hash) = match is_blob {
            true => ("asset-blobs", &rev.assets[0].hash),
            false => ("objects", &rev.content_hash),
        };
        let file = store.verso_dir().join(dir).join(hash);
        std::fs::copy(&file, env.path("alice/same")).unwrap();
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(env.path("alice").join(target), &file).unwrap();
        let pack = env.verso("alice", &["pack", "doc/notes.md"]).output();
        assert!(!pack.unwrap().status.success(), "{dir} {target}");
        assert!(!env.path("alice/doc/notes.verso").exists());
        std::fs::remove_dir_all(env.path("alice/doc")).unwrap();
    }

    // A revision's content by a path.
    env.write("alice/doc/notes.md", "# Notes\n");
    env.ok("alice", &["new", "doc/notes.md"]);
    let store = env.store("alice/doc/notes.md");
    let mut rev = head(&store);
    rev.parents = vec![rev.rev_id.clone()];
    rev.content_hash = env.path("alice/secret").to_str().unwrap().to_string();
    rev.rev_id = Revision::compute_id(
        &rev.parents,
        &rev.contributor,
        rev.message.as_deref(),
        &rev.content_hash,
        &rev.assets,
    );
    store.store_revision(&rev).unwrap();
    let show = env.verso("alice", &["show", "doc/notes.md", &rev.rev_id]);
    let output = { show }.output().unwrap();
    assert!(!output.status.success());
    let shown = [output.stdout, output.stderr].concat();
    assert!(!String::from_utf8(shown).unwrap().contains(SECRET));
}

/// Without all of the history, an older version can't be told from a change. The
/// user hears of that, once.
#[test]
fn a_missing_revision_is_reported_once() {
    let env = Env::new();
    let text = "![a](assets/a.pdf) ![b](assets/b.pdf)\n";
    env.write("alice/doc.md", text);
    let write = |data: &str| {
        for name in ["a", "b"] {
            env.write(&format!("alice/assets/{name}.pdf"), data);
        }
    };
    write("v1");
    env.ok("alice", &["new", "doc.md"]);
    let store = env.store("alice/doc.md");
    let first = head(&store).rev_id;
    for data in ["v2", "v3"] {
        write(data);
        env.ok("alice", &["commit", "doc.md"]);
    }
    std::fs::remove_file(store.verso_dir().join("objects").join(first)).unwrap();
    let warning = "part of the document's history is missing";

    // Known all the same.
    write("v2");
    let (status, warnings) = env.ok("alice", &["status", "doc.md"]);
    assert!(status.contains("0 modified"), "{status}");
    assert!(!warnings.contains(warning), "{warnings}");
    write("v1");
    let (status, warnings) = env.ok("alice", &["status", "doc.md"]);
    assert!(status.contains("2 modified"), "{status}");
    assert_eq!(warnings.matches(warning).count(), 1, "{warnings}");
    let (_, warnings) = env.ok("alice", &["commit", "doc.md"]);
    assert_eq!(warnings.matches(warning).count(), 1, "{warnings}");
}
