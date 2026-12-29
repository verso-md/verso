//! What is written over HTTP, as the browser does, is by the author the CLI
//! finds, wherever that is configured. Each test runs a real server.

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use verso_core::objects::{compute_agent_contributor_id, compute_contributor_id};

/// From the source that wins to the one used last.
const SOURCES: [&str; 5] = [
    "document",
    "environment",
    "author_rule",
    "user_config",
    "git",
];

#[derive(Clone, Copy, PartialEq)]
enum Server {
    Serve,
    Daemon,
}

struct Env {
    tmp: tempfile::TempDir,
    /// The sources that have an author, `<source>@example.com`.
    sources: &'static [&'static str],
}

impl Env {
    /// `docs/doc.md`, with an author in each of `sources`.
    fn new(sources: &'static [&'static str]) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env { tmp, sources };
        std::fs::create_dir_all(env.path("home/.verso")).unwrap();
        std::fs::create_dir(env.path("docs")).unwrap();
        std::fs::write(env.path("docs/doc.md"), "one\n").unwrap();
        run(env
            .verso(&["new", "docs/doc.md"])
            .env("VERSO_AUTHOR_NAME", "Setup")
            .env("VERSO_AUTHOR_EMAIL", "setup@example.com"));
        let config = env.config();
        let (start, rest) = config.split_once("[author]\n").unwrap();
        let rest = rest.find("\n[").map_or("", |end| &rest[end..]);
        let mut config = format!("{start}{rest}");
        assert!(!config.contains("setup@"), "{config}");
        let author = |source| {
            format!("\n[author]\nname = \"From {source}\"\nemail = \"{source}@example.com\"\n")
        };
        if sources.contains(&"document") {
            config += &author("document");
        }
        std::fs::write(env.config_path(), config).unwrap();
        let mut user_config = String::new();
        if sources.contains(&"user_config") {
            user_config += &author("user_config");
        }
        if sources.contains(&"author_rule") {
            let rule = author("author_rule").replace("[author]", "[[author_rules]]");
            user_config += &format!("{rule}path = '{}'\n", env.path("docs").display());
        }
        std::fs::write(env.path("home/.verso/config.toml"), user_config).unwrap();
        if sources.contains(&"git") {
            // Only in the document's repository, where no server is started.
            for args in [
                &["init", "-q"][..],
                &["config", "user.name", "Not the last"],
                &["config", "--add", "user.name", "From git"],
                &["config", "user.email", "git@example.com"],
            ] {
                let mut git = Command::new("git");
                run(env.isolate(git.args(args)).current_dir(env.path("docs")));
            }
        }
        env
    }

    fn path(&self, path: &str) -> PathBuf {
        self.tmp.path().join(path)
    }

    fn config_path(&self) -> PathBuf {
        self.path("docs/.verso.doc/config.toml")
    }

    fn config(&self) -> String {
        std::fs::read_to_string(self.config_path()).unwrap()
    }

    /// Run `cmd` without the identities of whoever runs the tests.
    fn isolate<'a>(&self, cmd: &'a mut Command) -> &'a mut Command {
        for (name, _) in std::env::vars_os() {
            let text = name.to_string_lossy();
            if text.starts_with("GIT_") || text.starts_with("VERSO_") {
                cmd.env_remove(name);
            }
        }
        cmd.current_dir(self.tmp.path())
            .env("HOME", self.path("home"))
            .env_remove("XDG_CONFIG_HOME")
            .env("GIT_CONFIG_GLOBAL", self.path("none"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CEILING_DIRECTORIES", self.tmp.path())
            .env("VERSO_HOME", self.path("home/.verso"))
            .env("VERSO_DAEMON_PORT", "0")
    }

    fn verso(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_verso"));
        self.isolate(cmd.args(args));
        if self.sources.contains(&"environment") {
            cmd.env("VERSO_AUTHOR_NAME", "From environment")
                .env("VERSO_AUTHOR_EMAIL", "environment@example.com");
        }
        cmd
    }

    /// Start a server, and return it with its port and the document's address.
    fn start(&self, server: Server) -> (Killed, u16, String) {
        // An agent's shell may have started it.
        let start = |args: &[&str]| {
            let mut cmd = self.verso(args);
            let cmd = cmd.env("VERSO_AGENT", "starter").stderr(Stdio::null());
            Killed(cmd.stdout(Stdio::null()).spawn().unwrap())
        };
        if server == Server::Serve {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            drop(listener);
            let flag = port.to_string();
            let args = ["serve", "docs/doc.md", "--no-open", "--strict-port"];
            let child = start(&[&args[..], &["--port", &flag]].concat());
            wait_for("verso serve", || {
                TcpStream::connect(("127.0.0.1", port)).is_ok()
            });
            return (child, port, String::new());
        }
        let child = start(&["daemon", "run", "--no-auth"]);
        let info = self.path("home/.verso/daemon.json");
        wait_for("the daemon", || info.exists());
        let link = run(&mut self.verso(&["open", "--no-open", "docs/doc.md"]));
        let rest = link.trim().strip_prefix("http://127.0.0.1:").unwrap();
        let (port, path) = rest.split_once('/').unwrap();
        let (_, page) = path.split_once("next=").unwrap();
        (child, port.parse().unwrap(), page.to_string())
    }

    /// Who made `HEAD`, the last comment and the last suggestion.
    fn writers(&self) -> [String; 3] {
        let read =
            |file: &str| std::fs::read_to_string(self.path("docs/.verso.doc").join(file)).unwrap();
        let head = read(&format!("objects/{}", read("HEAD").trim()));
        let line = head.lines().find_map(|l| l.strip_prefix("contributor:"));
        let records = read("comments.jsonl");
        let records: Vec<Value> = records
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let last = |is_suggestion: bool| {
            let is_it = |r: &&Value| r.get("replacement").is_some() == is_suggestion;
            let record = records.iter().rev().find(is_it).unwrap();
            record["contributor"].as_str().unwrap().to_string()
        };
        [line.unwrap().trim().to_string(), last(false), last(true)]
    }

    /// Commit, comment and suggest over HTTP, with `identity` in each request.
    fn write_over_http(&self, port: u16, page: &str, identity: &Value) -> [String; 3] {
        let doc = request(port, "GET", &format!("{page}/api/doc"), &Value::Null);
        let content = format!("{}\nmore\n", doc["content"].as_str().unwrap());
        let post = |path: &str, mut body: Value| {
            let fields = identity.as_object().unwrap().clone();
            body.as_object_mut().unwrap().extend(fields);
            request(port, "POST", &format!("{page}/api/{path}"), &body)
        };
        let saved = post("doc", json!({"content": content, "base_rev": doc["head"]}));
        post("comments", json!({"body": "hi"}));
        let anchor = json!({
            "rev": saved["rev_id"], "start": 0, "end": 3, "exact": "one",
            "prefix": "", "suffix": "\n\nmore\n",
        });
        post(
            "suggestions",
            json!({"replacement": "uno", "anchor": anchor}),
        );
        self.writers()
    }

    /// The name in the last record of contributor `id`.
    fn recorded_name(&self, id: &str) -> String {
        let path = self.path("docs/.verso.doc/contributors.jsonl");
        let text = std::fs::read_to_string(path).unwrap();
        let mut records = text
            .lines()
            .rev()
            .map(|l| serde_json::from_str::<Value>(l).unwrap());
        let record = records.find(|r| r["id"] == id).unwrap();
        record["name"].as_str().unwrap().to_string()
    }

    /// Record contributor `id` with an earlier name.
    fn record_old_name(&self, id: &str, email: &str) {
        let path = self.path("docs/.verso.doc/contributors.jsonl");
        let text = std::fs::read_to_string(&path).unwrap();
        let old = json!({"id": id, "name": "Old Name", "email": email});
        std::fs::write(path, format!("{text}{old}\n")).unwrap();
    }

    fn write_with_the_cli(&self) -> [String; 3] {
        let file = "docs/doc.md";
        let text = std::fs::read_to_string(self.path(file)).unwrap();
        std::fs::write(self.path(file), text + "\nfrom the CLI\n").unwrap();
        run(&mut self.verso(&["commit", file, "-m", "x"]));
        run(&mut self.verso(&["comment", file, "add", "hi"]));
        run(&mut self.verso(&["suggest", file, "create", "--line", "1", "eins"]));
        self.writers()
    }
}

/// A process that is killed when the test ends, however it ends.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn run(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{cmd:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// Send a request that must succeed, and return the JSON it answers with.
fn request(port: u16, method: &str, path: &str, body: &Value) -> Value {
    let (status, answer) = send(port, method, path, body);
    assert!((200..300).contains(&status), "{method} {path}: {answer}");
    answer
}

/// Send a request, and return the status and the JSON it answers with.
fn send(port: u16, method: &str, path: &str, body: &Value) -> (u16, Value) {
    send_with(port, method, path, "", body)
}

/// [`send`] with more header lines, each ending in `\r\n`.
fn send_with(port: u16, method: &str, path: &str, headers: &str, body: &Value) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let body = body.to_string();
    write!(
        stream,
        "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\n{headers}\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, serde_json::from_str(body).unwrap())
}

fn dana() -> Value {
    json!({"author_name": "Dana", "author_email": "dana@example.com"})
}

/// Each source comes before the ones after it, and before what the browser says.
fn writes_are_by_the_configured_author(server: Server) {
    for (i, source) in SOURCES.iter().enumerate() {
        let env = Env::new(&SOURCES[i..]);
        let config = env.config();
        let (_server, port, page) = env.start(server);
        let email = format!("{source}@example.com");
        let person = compute_contributor_id(&email);

        let doc = request(port, "GET", &format!("{page}/api/doc"), &Value::Null);
        let author = &doc["author"];
        assert_eq!(author["id"], person, "{author}");
        assert_eq!(author["name"], format!("From {source}"));
        assert_eq!(author["email"], email);
        assert_eq!(author["source"], *source);
        assert_eq!(author["document_config"], ".verso.doc/config.toml");
        let user_config = Path::new("~").join(".verso").join("config.toml");
        let user_config = user_config.to_str().unwrap();
        let docs = env.path("docs");
        let rule = format!("author_rules \"{}\" in {user_config}", docs.display());
        let name = match *source {
            "document" => ".verso.doc/config.toml",
            "environment" => "VERSO_AUTHOR_NAME and VERSO_AUTHOR_EMAIL",
            "author_rule" => &rule,
            "user_config" => user_config,
            _ => "git config",
        };
        assert_eq!(author["source_name"], name);
        assert_eq!(env.config(), config, "reading must not save the author");

        env.record_old_name(&person, &email);
        let mut identity = dana();
        let by = env.write_over_http(port, &page, &identity);
        assert_eq!(by, [(); 3].map(|()| person.clone()), "{source}");
        assert_eq!(env.recorded_name(&person), format!("From {source}"));
        identity["author_agent"] = json!("claude");
        let by = env.write_over_http(port, &page, &identity);
        let agent = compute_agent_contributor_id(&email, "claude");
        assert_eq!(by, [(); 3].map(|()| agent.clone()), "{source}");
        assert_eq!(env.config(), config);

        let by = env.write_with_the_cli();
        assert_eq!(by, [(); 3].map(|()| person.clone()), "{source}, CLI");
    }
}

#[test]
fn writes_through_serve_are_by_the_configured_author() {
    writes_are_by_the_configured_author(Server::Serve);
}

#[test]
fn writes_through_the_daemon_are_by_the_configured_author() {
    writes_are_by_the_configured_author(Server::Daemon);
}

#[test]
fn without_a_configured_author_the_browser_says_who_it_is() {
    for server in [Server::Serve, Server::Daemon] {
        let env = Env::new(&[]);
        let (_server, port, page) = env.start(server);
        let doc = request(port, "GET", &format!("{page}/api/doc"), &Value::Null);
        assert_eq!(doc["author"], Value::Null);
        let id = compute_contributor_id("dana@example.com");
        env.record_old_name(&id, "dana@example.com");
        let by = env.write_over_http(port, &page, &dana());
        assert_eq!(by, [(); 3].map(|()| id.clone()));
        // Only a configured author renames a known contributor.
        assert_eq!(env.recorded_name(&id), "Old Name");
    }
}

/// The user config may name an author, so a write fails rather than be recorded
/// as someone else. The page can still be read.
#[test]
fn an_invalid_user_config_fails_writes_but_not_reads() {
    let env = Env::new(&["git"]);
    std::fs::write(env.path("home/.verso/config.toml"), "[author\n").unwrap();
    let (_server, port, page) = env.start(Server::Serve);
    let doc = request(port, "GET", &format!("{page}/api/doc"), &Value::Null);
    assert_eq!(doc["author"], Value::Null);
    let mut body = dana();
    body["body"] = json!("hi");
    let (status, answer) = send(port, "POST", "/api/comments", &body);
    assert_eq!(status, 500, "{answer}");
    let error = answer["error"].as_str().unwrap();
    assert!(error.contains("invalid user config"), "{error}");
    let comments = std::fs::read_to_string(env.path("docs/.verso.doc/comments.jsonl"));
    assert_eq!(comments.unwrap(), "");
}

#[test]
fn a_blank_email_is_no_author() {
    let env = Env::new(&["environment", "user_config"]);
    let blank = "\n[author]\nname = \"Nobody\"\nemail = \" \"\n";
    std::fs::write(env.config_path(), env.config() + blank).unwrap();
    let (_server, port, page) = env.start(Server::Serve);
    let by = env.write_over_http(port, &page, &dana());
    let person = compute_contributor_id("environment@example.com");
    assert_eq!(by, [(); 3].map(|()| person.clone()));
}

/// Also in a server that is already running.
#[test]
fn after_config_set_author_the_browser_and_the_cli_use_the_new_author() {
    for server in [Server::Serve, Server::Daemon] {
        let env = Env::new(&SOURCES);
        let (_server, port, page) = env.start(server);
        let old = compute_contributor_id("document@example.com");
        let by = env.write_over_http(port, &page, &dana());
        assert_eq!(by, [(); 3].map(|()| old.clone()));

        let author = "Alice <alice@work.example>";
        run(&mut env.verso(&["config", "docs/doc.md", "set", "author", author]));
        let doc = request(port, "GET", &format!("{page}/api/doc"), &Value::Null);
        assert_eq!(doc["author"]["email"], "alice@work.example");
        assert_eq!(doc["author"]["source"], "document");
        let alice = compute_contributor_id("alice@work.example");
        let by = env.write_over_http(port, &page, &dana());
        assert_eq!(by, [(); 3].map(|()| alice.clone()));
        let by = env.write_with_the_cli();
        assert_eq!(by, [(); 3].map(|()| alice.clone()));
    }
}

/// A page that shows another author than the one configured by now is told so,
/// and nothing is recorded.
#[test]
fn a_write_is_refused_if_the_page_shows_another_author() {
    let env = Env::new(&["git"]);
    let (_server, port, _) = env.start(Server::Serve);
    let doc = request(port, "GET", "/api/doc", &Value::Null);
    let git = doc["author"]["id"].as_str().unwrap().to_string();
    let anchor = json!({
        "rev": doc["head"], "start": 0, "end": 3, "exact": "one", "prefix": "", "suffix": "\n",
    });
    let new = json!({"body": "hi", "replacement": "uno", "anchor": anchor});
    let post = |path: &str, shown: &str, mut body: Value| {
        body.as_object_mut()
            .unwrap()
            .extend(dana().as_object().unwrap().clone());
        let shown = format!("X-Verso-Shown-Author: {shown}\r\n");
        send_with(port, "POST", &format!("/api/{path}"), &shown, &body)
    };
    let (status, comment) = post("comments", &git, new.clone());
    assert_eq!((status, &comment["contributor"]), (201, &json!(git)));
    let (status, suggestion) = post("suggestions", &git, new.clone());
    assert_eq!(status, 201, "{suggestion}");

    // Another command saves an author meanwhile.
    let saved = "\n[author]\nname = \"Bob\"\nemail = \"bob@example.com\"\n";
    std::fs::write(env.config_path(), env.config() + saved).unwrap();
    let bob = compute_contributor_id("bob@example.com");
    let store = |file: &str| std::fs::read(env.path("docs/.verso.doc").join(file)).unwrap();
    let files = ["HEAD", "comments.jsonl", "contributors.jsonl"];
    let before = files.map(store);
    let id = |item: &Value| item["id"].as_str().unwrap().to_string();
    let (comment, suggestion) = (id(&comment), id(&suggestion));
    let save = json!({"content": "two\n", "base_rev": doc["head"]});
    let edit = json!({
        "base_rev": doc["head"], "edits": [{"anchor": anchor, "replacement": "two"}],
    });
    for (path, body) in [
        ("comments".to_string(), &new),
        (format!("comments/{comment}/resolve"), &json!({})),
        ("suggestions".to_string(), &new),
        (format!("suggestions/{suggestion}/accept"), &json!({})),
        (format!("suggestions/{suggestion}/reject"), &json!({})),
        ("doc".to_string(), &save),
        ("doc/edits".to_string(), &edit),
    ] {
        for shown in [git.as_str(), "none"] {
            let (status, answer) = post(&path, shown, body.clone());
            assert_eq!(status, 409, "{path}: {answer}");
            assert_eq!(answer["code"], "AUTHOR_CHANGED", "{path}");
            assert_eq!(answer["author"]["id"], bob, "{path}");
        }
    }
    assert!(files.map(store) == before);
    let (status, answer) = post("doc", &bob, save);
    assert_eq!(status, 200, "{answer}");
}
