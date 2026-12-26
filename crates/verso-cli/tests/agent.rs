//! End-to-end tests of `--agent` and `VERSO_AGENT` (CLI reference §8.1).

use serde_json::Value;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Contributor IDs from spec §5.1.1.
const ALICE: &str = "ff8d9819fc0e12bf";
const CLAUDE: &str = "fa72eac7a672613c";

const PERSON: &str = "Alice <alice@example.com>";
const AGENT: &str = "claude for Alice <alice@example.com>";

/// A directory with one document, `doc.md`.
struct Env {
    tmp: tempfile::TempDir,
}

impl Env {
    /// The document is created by `verso <global args> new doc.md`.
    fn new(global: &[&str]) -> Self {
        let env = Env {
            tmp: tempfile::tempdir().unwrap(),
        };
        env.ok(&[global, &["new", "doc.md"]].concat());
        env
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_verso"));
        cmd.args(args)
            .current_dir(self.tmp.path())
            .env("VERSO_HOME", self.tmp.path().join("home"))
            .env("VERSO_DAEMON_PORT", "0")
            .env("VERSO_AUTHOR_NAME", "Alice")
            .env("VERSO_AUTHOR_EMAIL", "alice@example.com")
            .env_remove("VERSO_AGENT");
        cmd
    }

    fn ok(&self, args: &[&str]) -> String {
        stdout_of(self.command(args).output().unwrap())
    }

    fn ok_with_env(&self, agent: &str, args: &[&str]) -> String {
        let mut cmd = self.command(args);
        stdout_of(cmd.env("VERSO_AGENT", agent).output().unwrap())
    }

    fn write(&self, text: &str) {
        std::fs::write(self.tmp.path().join("doc.md"), text).unwrap();
    }

    fn store(&self, file: &str) -> PathBuf {
        self.tmp.path().join(".verso.doc").join(file)
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.store(file)).unwrap()
    }

    /// The contributor of the HEAD revision.
    fn head_contributor(&self) -> String {
        let head = self.read("HEAD");
        let rev = self.read(&format!("objects/{}", head.trim()));
        let line = rev.lines().find_map(|l| l.strip_prefix("contributor:"));
        line.unwrap_or_else(|| panic!("no contributor in {rev}"))
            .trim()
            .to_string()
    }

    /// The last record appended to `comments.jsonl`.
    fn last_record(&self) -> Value {
        serde_json::from_str(self.read("comments.jsonl").lines().last().unwrap()).unwrap()
    }

    fn contributors(&self) -> Vec<Value> {
        let text = self.read("contributors.jsonl");
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// The config names the person only.
    fn assert_config_has_no_agent(&self) {
        let config = self.read("config.toml");
        assert!(config.contains("alice@example.com"), "{config}");
        assert!(!config.contains("claude"), "{config}");
        assert!(!config.contains(CLAUDE), "{config}");
    }
}

fn stdout_of(out: Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn flag_and_variable_record_the_same_agent_and_the_config_keeps_the_person() {
    let env = Env::new(&[]);
    assert_eq!(env.head_contributor(), ALICE);

    env.write("one\n");
    env.ok_with_env("claude", &["commit", "-m", "variable"]);
    assert_eq!(env.head_contributor(), CLAUDE);
    env.assert_config_has_no_agent();

    env.write("two\n");
    env.ok(&["commit", "-m", "flag", "--agent", "claude"]);
    assert_eq!(env.head_contributor(), CLAUDE);
    env.assert_config_has_no_agent();

    env.write("three\n");
    env.ok(&["commit", "-m", "person"]);
    assert_eq!(env.head_contributor(), ALICE);

    // Another spelling is the same agent, and doesn't rewrite its record.
    env.write("four\n");
    env.ok_with_env(
        "other",
        &["--agent", " Claude ", "commit", "-m", "flag wins"],
    );
    assert_eq!(env.head_contributor(), CLAUDE);
    assert_eq!(
        env.contributors(),
        [
            serde_json::json!({"id": ALICE, "name": "Alice", "email": "alice@example.com"}),
            serde_json::json!({
                "id": CLAUDE, "name": "Alice", "email": "alice@example.com", "agent": "claude"
            }),
        ]
    );
}

/// The agent that creates a document saves only the person to its config.
#[test]
fn new_by_an_agent_saves_the_person() {
    let env = Env::new(&["--agent", "claude"]);
    assert_eq!(env.head_contributor(), CLAUDE);
    env.assert_config_has_no_agent();
    env.write("one\n");
    env.ok(&["commit", "-m", "person"]);
    assert_eq!(env.head_contributor(), ALICE);
}

#[test]
fn a_saved_contributor_id_is_ignored() {
    let env = Env::new(&[]);
    let config = env.read("config.toml");
    let config = config.replace(
        "[author]\n",
        "[author]\ncontributor_id = \"0123456789abcdef\"\n",
    );
    assert!(config.contains("0123456789abcdef"), "{config}");
    std::fs::write(env.store("config.toml"), &config).unwrap();
    env.write("one\n");
    env.ok_with_env("claude", &["commit", "-m", "agent"]);
    assert_eq!(env.head_contributor(), CLAUDE);
    env.write("two\n");
    env.ok(&["commit", "-m", "person"]);
    assert_eq!(env.head_contributor(), ALICE);
    assert_eq!(env.read("config.toml"), config);
}

#[test]
fn a_blank_name_records_the_person() {
    let env = Env::new(&[]);
    for (i, blank) in ["", " \t"].into_iter().enumerate() {
        env.write(&format!("flag {i}\n"));
        env.ok_with_env("claude", &["commit", "-m", "x", "--agent", blank]);
        assert_eq!(env.head_contributor(), ALICE);
        env.write(&format!("variable {i}\n"));
        env.ok_with_env(blank, &["commit", "-m", "x"]);
        assert_eq!(env.head_contributor(), ALICE);
    }
    assert_eq!(env.contributors().len(), 1);
}

/// A name that can't be recorded fails the commands that would record it, and
/// only those.
#[test]
fn a_malformed_name_is_an_error() {
    let env = Env::new(&[]);
    env.write("one\n");
    let head = env.read("HEAD");
    let out = env
        .command(&["commit", "-m", "x"])
        .env("VERSO_AGENT", "cla\nude")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("VERSO_AGENT"), "{err}");
    assert_eq!(env.read("HEAD"), head);
    env.ok_with_env("cla\nude", &["status"]);

    // `apply --commit` fails before it changes the file.
    env.ok(&["commit", "-m", "x"]);
    env.ok(&["suggest", "doc.md", "create", "--line", "1", "uno"]);
    let id = env.last_record()["id"].as_str().unwrap().to_string();
    let out = env
        .command(&["suggest", "doc.md", "apply", &id, "--commit"])
        .env("VERSO_AGENT", "cla\nude")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = std::fs::read_to_string(env.tmp.path().join("doc.md")).unwrap();
    assert_eq!(text, "one\n");
}

/// `CLAUDECODE` and the like don't make an agent.
#[test]
fn agents_are_not_detected() {
    let env = Env::new(&[]);
    env.write("one\n");
    let mut cmd = env.command(&["commit", "-m", "x"]);
    stdout_of(cmd.env("CLAUDECODE", "1").output().unwrap());
    assert_eq!(env.head_contributor(), ALICE);
}

#[test]
fn comments_suggestions_and_resolved_by_carry_the_agent() {
    let env = Env::new(&[]);
    env.write("one\n");
    env.ok(&["commit", "-m", "person"]);
    let agent = |args: &[&str]| env.ok_with_env("claude", args);

    agent(&["comment", "doc.md", "add", "Hm", "--line", "1"]);
    let comment = env.last_record();
    assert_eq!(comment["contributor"], CLAUDE);
    let id = comment["id"].as_str().unwrap();

    agent(&["comment", "doc.md", "add", "Reply", "--reply-to", id]);
    assert_eq!(env.last_record()["contributor"], CLAUDE);

    env.ok(&["comment", "doc.md", "add", "Mine"]);
    let mine = env.last_record();
    assert_eq!(mine["contributor"], ALICE);
    agent(&["comment", "doc.md", "resolve", mine["id"].as_str().unwrap()]);
    let resolved = env.last_record();
    assert_eq!(resolved["contributor"], ALICE);
    assert_eq!(resolved["resolved_by"], CLAUDE);

    agent(&["suggest", "doc.md", "create", "--line", "1", "uno"]);
    let suggestion = env.last_record();
    assert_eq!(suggestion["contributor"], CLAUDE);
    let id = suggestion["id"].as_str().unwrap();
    agent(&["suggest", "doc.md", "apply", id, "--commit"]);
    assert_eq!(env.head_contributor(), CLAUDE);

    // `--author` names the person; the agent is added to it.
    let bob = "Bob <bob@example.com>";
    agent(&["comment", "doc.md", "add", "Hi", "--author", bob]);
    let id = verso_core::objects::compute_agent_contributor_id("bob@example.com", "claude");
    assert_eq!(env.last_record()["contributor"], id);
    let list = env.ok(&["comment", "doc.md", "list"]);
    assert!(list.contains(&format!("claude for {bob}")), "{list}");
    env.assert_config_has_no_agent();
}

#[test]
fn output_shows_the_agent_and_the_person() {
    let env = Env::new(&[]);
    env.write("one\n");
    env.ok_with_env("claude", &["commit", "-m", "agent"]);
    let head = env.read("HEAD");
    let agent_line = format!("Contributor: {AGENT}\n");
    let person_line = format!("Contributor: {PERSON}\n");

    let log = env.ok(&["log"]);
    assert!(log.contains(&agent_line), "{log}");
    assert!(log.contains(&person_line), "{log}");
    for args in [&["status"][..], &["show", head.trim()]] {
        let out = env.ok(args);
        assert!(out.contains(&agent_line), "{out}");
    }

    let agent = |args: &[&str]| env.ok_with_env("claude", args);
    agent(&["comment", "doc.md", "add", "From the agent"]);
    env.ok(&["comment", "doc.md", "add", "From the person"]);
    let list = env.ok(&["comment", "doc.md", "list"]);
    assert_eq!(list.matches(AGENT).count(), 1, "{list}");
    assert_eq!(list.matches(PERSON).count(), 2, "{list}");
    let person = env.last_record();
    agent(&[
        "comment",
        "doc.md",
        "resolve",
        person["id"].as_str().unwrap(),
    ]);

    agent(&["suggest", "doc.md", "create", "--line", "1", "uno"]);
    let list = env.ok(&["suggest", "doc.md", "list"]);
    assert!(list.contains(&format!("Author: {AGENT}\n")), "{list}");

    // `diff` shows people by ID.
    env.write("two\n");
    let diff = env.ok(&["diff"]);
    assert!(diff.contains(&format!("  {AGENT}\n")), "{diff}");
    let resolved = format!("  {ALICE} [resolved by {AGENT}]");
    assert!(diff.contains(&resolved), "{diff}");
}

/// An older verso can drop `agent` from a record, a faulty tool can write a
/// malformed one, and the person's name can change. The agent's next write
/// brings its record up to date.
#[test]
fn the_agents_record_is_kept_up_to_date() {
    let env = Env::new(&["--agent", "claude"]);
    let record = env.read("contributors.jsonl");
    for (i, bad) in ["", r#","agent":"""#, r#","agent":" claude ""#]
        .into_iter()
        .enumerate()
    {
        let broken = record.replace(r#","agent":"claude""#, bad);
        assert_ne!(broken, record);
        std::fs::write(env.store("contributors.jsonl"), broken).unwrap();
        env.write(&format!("one {i}\n"));
        env.ok_with_env("claude", &["commit", "-m", "x"]);
        assert_eq!(env.contributors().len(), 2, "{bad:?}");
        assert_eq!(env.contributors()[1]["agent"], "claude", "{bad:?}");
    }

    let config = env.read("config.toml").replace("Alice", "Alicia");
    std::fs::write(env.store("config.toml"), config).unwrap();
    env.write("two\n");
    env.ok_with_env("claude", &["commit", "-m", "x"]);
    let last = env.contributors().pop().unwrap();
    assert_eq!(last["name"], "Alicia");
    assert_eq!(last["agent"], "claude");
}

#[test]
fn an_agent_for_a_nameless_person_is_shown() {
    let env = Env::new(&[]);
    let mut cmd = env.command(&["--agent", "claude", "new", "other.md"]);
    stdout_of(cmd.env("VERSO_AUTHOR_NAME", "").output().unwrap());
    let status = env.ok(&["status", "other.md"]);
    assert!(
        status.contains("claude for <alice@example.com>"),
        "{status}"
    );
}

/// A merge an agent runs is still by `verso-merge`.
#[test]
fn merges_are_not_the_agents() {
    let env = Env::new(&[]);
    env.write("one\n\ntwo\n\nthree\n");
    env.ok(&["commit", "-m", "base"]);
    env.ok(&["pack", "doc.md"]);
    let copy = env.tmp.path().join("copy");
    std::fs::create_dir(&copy).unwrap();
    std::fs::rename(env.tmp.path().join("doc.verso"), copy.join("doc.verso")).unwrap();
    env.ok(&["unpack", "copy/doc.verso"]);

    std::fs::write(copy.join("doc.md"), "one\n\ntwo\n\nTHREE\n").unwrap();
    env.ok(&["commit", "-m", "theirs", "copy/doc.md"]);
    env.write("ONE\n\ntwo\n\nthree\n");
    env.ok(&["commit", "-m", "ours", "doc.md"]);
    env.ok_with_env("claude", &["merge", "doc.md", "--from", "copy"]);
    let contributor = env.head_contributor();
    assert!(contributor.starts_with("verso-merge"), "{contributor}");
}

/// Kills the server when dropped.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// POST JSON and return the response body.
fn post(port: u16, path: &str, headers: &str, body: Value) -> String {
    let body = body.to_string();
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        stream,
        "POST {path} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n{headers}\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap();
    assert!(status.starts_with('2'), "POST {path}: {response}");
    body.to_string()
}

/// Edit, comment and resolve over HTTP, and check that Alice did it all.
fn assert_http_writes_are_the_persons(env: &Env, port: u16, api: &str, headers: &str) {
    let before = env.read("HEAD");
    let edit = serde_json::json!({"content": "from the browser\n", "base_rev": before.trim()});
    post(port, &format!("{api}/doc"), headers, edit);
    assert_ne!(env.read("HEAD"), before);
    assert_eq!(env.head_contributor(), ALICE);

    let comment = serde_json::json!({"body": "from the browser"});
    post(port, &format!("{api}/comments"), headers, comment);
    let comment = env.last_record();
    assert_eq!(comment["contributor"], ALICE);
    let id = comment["id"].as_str().unwrap();
    let resolve = format!("{api}/comments/{id}/resolve");
    post(port, &resolve, headers, serde_json::json!({}));
    assert_eq!(env.last_record()["resolved_by"], ALICE);
}

#[test]
fn serve_ignores_the_agent() {
    let env = Env::new(&["--agent", "claude"]);
    let port = TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .unwrap()
        .port();
    let port_arg = port.to_string();
    let mut cmd = env.command(&["serve", "doc.md", "--no-open", "--strict-port"]);
    cmd.args(["--agent", "claude", "--port", &port_arg])
        .env("VERSO_AGENT", "claude")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _server = Server(cmd.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(60);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "verso serve didn't start");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_http_writes_are_the_persons(&env, port, "/api", "");
}

#[test]
fn the_daemon_ignores_the_agent() {
    /// Stops this test's daemon, even if the test fails.
    struct Stop<'a>(&'a Env);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = self.0.command(&["daemon", "stop"]).output();
        }
    }

    let env = Env::new(&["--agent", "claude"]);
    let _stop = Stop(&env);
    let open = ["--agent", "claude", "open", "--no-open", "doc.md"];
    let url = env.ok_with_env("claude", &open);

    let home = env.tmp.path().join("home");
    let info = std::fs::read(home.join("daemon.json")).unwrap();
    let info: Value = serde_json::from_slice(&info).unwrap();
    let port = info["port"].as_u64().unwrap() as u16;
    let token = std::fs::read_to_string(home.join("daemon.token")).unwrap();
    let auth = format!("Authorization: Bearer {}\r\n", token.trim());

    let (_, page) = url.trim().split_once("&next=").unwrap();
    assert_http_writes_are_the_persons(&env, port, &format!("{page}/api"), &auth);
}
