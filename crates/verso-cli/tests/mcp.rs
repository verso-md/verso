//! End-to-end tests of `verso mcp`: JSON-RPC over stdin and stdout.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

/// Only so that a hang fails the test. Not a limit on how long anything takes.
const HANG: Duration = Duration::from_secs(300);

const TEXT: &str = "# Plan\n\nSales grew 40% last year.\n\n- First\n- Second\n\nThe end.\n";

/// A directory with one document, `doc.md`, whose text is [`TEXT`]. The only
/// author identity is the one in git config, not used for the document yet.
struct Env {
    tmp: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let env = Env {
            tmp: tempfile::tempdir().unwrap(),
        };
        std::fs::write(
            env.tmp.path().join("gitconfig"),
            "[user]\n\tname = Git User\n\temail = git@example.com\n",
        )
        .unwrap();
        env.write(TEXT);
        env.cli(&["new", "doc.md"]);
        forget_author(&env.store("config.toml"));
        env
    }

    fn command(&self, args: &[&str]) -> Command {
        let dir = self.tmp.path();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_verso"));
        cmd.args(args)
            .current_dir(dir)
            .env("HOME", dir)
            .env("VERSO_HOME", dir.join("home"))
            .env("VERSO_DAEMON_PORT", "0")
            // Many writers wait for one lock here, maybe on a busy machine.
            .env("VERSO_LOCK_TIMEOUT", "300")
            .env("GIT_CONFIG_GLOBAL", dir.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CEILING_DIRECTORIES", dir);
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_CONFIG",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
            "VERSO_AUTHOR_NAME",
            "VERSO_AUTHOR_EMAIL",
            "VERSO_AGENT",
        ] {
            cmd.env_remove(name);
        }
        cmd
    }

    /// Run a CLI command, which must succeed, and return its stdout.
    fn cli(&self, args: &[&str]) -> String {
        let out = self.command(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "verso {args:?} failed: {stderr}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn write(&self, text: &str) {
        std::fs::write(self.tmp.path().join("doc.md"), text).unwrap();
    }

    fn store(&self, file: &str) -> PathBuf {
        self.tmp.path().join(".verso.doc").join(file)
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.store(file)).unwrap_or_default()
    }

    fn text(&self) -> String {
        std::fs::read_to_string(self.tmp.path().join("doc.md")).unwrap()
    }

    /// Start `verso mcp` and do the handshake.
    fn serve(&self, args: &[&str]) -> Client {
        self.serve_command(self.command(&[&["mcp"], args].concat()))
    }

    fn serve_command(&self, mut command: Command) -> Client {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (sender, lines) = channel();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in stdout.lines() {
                if sender.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let mut client = Client {
            stdin: child.stdin.take(),
            child,
            lines,
            next_id: 0,
            server_info: Value::Null,
        };
        client.server_info = client.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" },
            }),
        );
        client.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        client
    }
}

/// Remove the identity that `verso new` saved, for its first use to come later.
fn forget_author(config: &Path) {
    let mut table: toml::Table = toml::from_str(&std::fs::read_to_string(config).unwrap()).unwrap();
    table.remove("author").expect("`new` saves the author");
    std::fs::write(config, toml::to_string(&table).unwrap()).unwrap();
}

struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    next_id: u64,
    server_info: Value,
}

impl Client {
    fn send(&mut self, message: Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{message}").unwrap();
    }

    /// The next line of stdout, which must be a protocol message.
    fn receive(&self) -> Value {
        let line = self.lines.recv_timeout(HANG).expect("no answer");
        parse_message(&line)
    }

    /// Send a request and return its `result`.
    fn request(&mut self, method: &str, params: Value) -> Value {
        let response = self.exchange(method, params);
        assert!(response["result"].is_object(), "{response}");
        response["result"].clone()
    }

    fn exchange(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let response = self.receive();
        assert_eq!(response["id"], id, "{response}");
        response
    }

    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        let params = json!({ "name": tool, "arguments": arguments });
        self.request("tools/call", params)
    }

    /// Call a tool that must succeed, and return its data.
    fn ok(&mut self, tool: &str, arguments: Value) -> Value {
        let result = self.call(tool, arguments);
        assert_ne!(result["isError"], true, "{result}");
        data(&result)
    }

    /// Call a tool that must fail, and return the error.
    fn err(&mut self, tool: &str, arguments: Value) -> Value {
        let result = self.call(tool, arguments);
        assert_eq!(result["isError"], true, "{result}");
        data(&result)["error"].clone()
    }

    /// Close stdin. The server must stop by itself, with nothing but protocol
    /// messages left on stdout. Returns its stderr.
    fn close(mut self) -> String {
        drop(self.stdin.take());
        let out = self.child.wait_with_output().unwrap();
        for line in self.lines.iter() {
            parse_message(&line);
        }
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(out.status.success(), "{stderr}");
        stderr
    }
}

fn parse_message(line: &str) -> Value {
    let message: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
    assert_eq!(message["jsonrpc"], "2.0", "{line}");
    message
}

/// The structured content of a tool result. Clients that don't know that get
/// the same as text.
fn data(result: &Value) -> Value {
    let text = result["content"][0]["text"].as_str().unwrap();
    let from_text: Value = serde_json::from_str(text).unwrap();
    assert_eq!(result["structuredContent"], from_text);
    from_text
}

/// The token of the block whose text is `text`.
fn token(document: &Value, text: &str) -> String {
    let blocks = document["blocks"].as_array().unwrap();
    let block = blocks.iter().find(|block| block["text"] == text);
    let block = block.unwrap_or_else(|| panic!("no block {text:?} in {document}"));
    block["token"].as_str().unwrap().to_string()
}

#[test]
fn lists_and_calls_every_tool() {
    let env = Env::new();
    let mut client = env.serve(&[]);
    assert_eq!(client.server_info["serverInfo"]["name"], "verso");
    assert!(client.server_info["capabilities"]["tools"].is_object());

    let tools = client.request("tools/list", json!({}));
    let tools = tools["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "create",
            "guide",
            "read",
            "status",
            "comment",
            "suggest",
            "list_annotations",
            "edit",
            "accept",
            "reject",
            "resolve",
            "log"
        ]
    );
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        let edits = ["edit", "accept"].contains(&name);
        let decides = ["reject", "resolve"].contains(&name);
        let writes = edits || decides || ["create", "comment", "suggest"].contains(&name);
        assert_eq!(tool["annotations"]["readOnlyHint"], !writes, "{tool}");
        assert_eq!(
            tool["annotations"]["destructiveHint"],
            decides || edits,
            "{tool}"
        );
        let description = tool["description"].as_str().unwrap();
        assert_eq!(description.contains("verso push"), writes, "{tool}");
        assert_eq!(description.contains("auto_push = false"), edits, "{tool}");
        let required = tool["inputSchema"]["required"].as_array();
        let needs_path = required.is_some_and(|r| r.contains(&json!("path")));
        assert_eq!(needs_path, tool["name"] != "guide", "{tool}");
    }

    let topics = client.call("guide", json!({}));
    let topics = topics["content"][0]["text"].as_str().unwrap();
    assert!(topics.contains("review") && topics.contains("mcp"));
    let guide = client.call("guide", json!({ "topic": "mcp" }));
    let guide = guide["content"][0]["text"].as_str().unwrap();
    assert_eq!(guide, env.cli(&["guide", "mcp"]));

    // read → suggest → comment, with nothing but tokens from `read`.
    let document = client.ok("read", json!({ "path": "doc.md" }));
    assert_eq!(document["modified"], false);
    assert_eq!(document["total_blocks"], 5);
    assert_eq!(document["remaining_blocks"], 0);
    assert!(document.get("next_offset").is_none());
    let sales = "Sales grew 40% last year.";
    let suggestion = client.ok(
        "suggest",
        json!({
            "path": "doc.md",
            "anchor": token(&document, sales),
            "replacement": "Sales grew 38% last year.",
        }),
    );
    assert_eq!(suggestion["exact"], sales);
    assert_eq!(suggestion["status"], "pending");
    let comment = client.ok(
        "comment",
        json!({ "path": "doc.md", "anchor": token(&document, "Second"), "text": "Why?" }),
    );
    assert_eq!(comment["exact"], "Second");
    let reply = client.ok(
        "comment",
        json!({ "path": "doc.md", "reply_to": comment["id"], "text": "Because." }),
    );
    assert_eq!(reply["reply_to"], comment["id"]);
    // An absolute path, and a comment on the whole document.
    let path = env.tmp.path().join("doc.md");
    let general = client.ok("comment", json!({ "path": path, "text": "Good" }));
    assert!(general.get("exact").is_none());

    let head = env.read("HEAD");
    assert_eq!(
        client.ok("status", json!({ "path": "doc.md" })),
        json!({
            "head": head.trim(),
            "modified": false,
            "open_comments": 2,
            "pending_suggestions": 1,
        })
    );

    let list = client.ok("list_annotations", json!({ "path": "doc.md" }));
    assert_eq!(list["threads"][0]["id"], comment["id"]);
    assert_eq!(list["threads"][0]["exact"], "Second");
    assert_eq!(list["threads"][0]["anchor_state"], "attached");
    assert_eq!(list["threads"][0]["token"], token(&document, "Second"));
    assert_eq!(list["threads"][0]["line"], 6);
    assert_eq!(list["head"], head.trim());
    assert_eq!(list["threads"][0]["replies"], json!([reply]));
    assert_eq!(list["threads"][1]["id"], general["id"]);
    assert!(list["threads"][1].get("line").is_none());
    let mut located = suggestion.clone();
    located["token"] = json!(token(&document, sales));
    located["line"] = json!(3);
    assert_eq!(list["suggestions"], json!([located]));

    // Resolved in the terminal meanwhile.
    env.cli(&[
        "comment",
        "doc.md",
        "resolve",
        comment["id"].as_str().unwrap(),
    ]);
    let list = client.ok("list_annotations", json!({ "path": "doc.md" }));
    assert_eq!(list["threads"].as_array().unwrap().len(), 1);
    let all = json!({ "path": "doc.md", "include_closed": true });
    let list = client.ok("list_annotations", all);
    assert_eq!(list["threads"][0]["status"], "resolved");
    assert_eq!(list["threads"][0]["replies"][0]["text"], "Because.");

    client.close();
    // None of these tools changes the document.
    assert_eq!(env.text(), TEXT);
    assert_eq!(env.read("HEAD"), head);
}

#[test]
fn quotes_occurrences_and_deletions() {
    let env = Env::new();
    env.write("one two one\n");
    env.cli(&["commit", "doc.md", "-m", "x"]);
    let mut client = env.serve(&[]);

    let args = json!({ "path": "doc.md", "exact": "one", "replacement": "" });
    let error = client.err("suggest", args);
    assert_eq!(error["code"], "ambiguous");
    assert_eq!(error["candidates"].as_array().unwrap().len(), 2);
    assert!(error["hint"].as_str().unwrap().contains("`occurrence`"));
    let second = &error["candidates"][1]["occurrence"];

    let args = json!({ "path": "doc.md", "exact": "one", "occurrence": second, "replacement": "" });
    let suggestion = client.ok("suggest", args);
    assert_eq!(suggestion["prefix"], "one two ");
    assert_eq!(suggestion["replacement"], "");
    client.close();
}

#[test]
fn long_documents_are_read_in_pages() {
    let env = Env::new();
    let mut text: String = (0..120).map(|i| format!("Paragraph {i}.\n\n")).collect();
    text.push_str(&"é".repeat(5000));
    env.write(&(text + "\n"));
    let mut client = env.serve(&[]);

    let mut seen = 0;
    let mut offset = Some(json!(0));
    let mut last = Value::Null;
    while let Some(from) = offset {
        let page = client.ok("read", json!({ "path": "doc.md", "offset": from }));
        assert_eq!(page["modified"], true);
        assert_eq!(page["total_blocks"], 121);
        let blocks = page["blocks"].as_array().unwrap();
        assert!((1..=50).contains(&blocks.len()));
        seen += blocks.len();
        assert_eq!(page["remaining_blocks"], 121 - seen);
        last = blocks.last().unwrap().clone();
        offset = page.get("next_offset").cloned();
    }
    assert_eq!(seen, 121);
    assert_eq!(last["cut"], true);
    assert_eq!(last["text"].as_str().unwrap().chars().count(), 2000);

    let args = json!({ "path": "doc.md", "offset": 120, "max_block_chars": 9000 });
    let whole = client.ok("read", args);
    assert_eq!(whole["blocks"][0]["cut"], false);

    let args = json!({ "path": "doc.md", "grep": "PARAGRAPH  11", "limit": 4 });
    let found = client.ok("read", args);
    assert_eq!(found["matching_blocks"], 11);
    assert_eq!(found["next_offset"], 4);
    client.close();
}

#[test]
fn errors_are_structured_and_the_server_keeps_running() {
    let env = Env::new();
    std::fs::write(env.tmp.path().join("plain.md"), "Hi\n").unwrap();
    let mut client = env.serve(&[]);

    for path in ["plain.md", "missing.md", "doc.txt", "", "/"] {
        for tool in ["read", "status", "list_annotations", "log"] {
            let error = client.err(tool, json!({ "path": path }));
            assert_eq!(error["code"], "not_a_document", "{path:?}: {error}");
            assert!(!error["message"].as_str().unwrap().is_empty());
        }
    }

    let args = json!({ "path": "doc.md", "exact": "Sales grew 45% last year", "text": "?" });
    let error = client.err("comment", args);
    assert_eq!(error["code"], "no_match");
    let document = client.ok("read", json!({ "path": "doc.md" }));
    let sales = "Sales grew 40% last year.";
    assert_eq!(error["candidates"][0]["text"], sales);
    assert_eq!(error["candidates"][0]["token"], token(&document, sales));

    let anchor = token(&document, "First");
    for (tool, args) in [
        ("comment", json!({ "text": " " })),
        ("comment", json!({ "text": "x", "quote": "First" })),
        ("comment", json!({ "text": "x", "occurrence": 1 })),
        ("comment", json!({ "text": "x", "reply_to": "" })),
        (
            "comment",
            json!({ "text": "x", "reply_to": "ab", "anchor": anchor }),
        ),
        (
            "comment",
            json!({ "text": "x", "exact": "First", "anchor": anchor }),
        ),
        (
            "comment",
            json!({ "text": "x", "exact": "First", "occurrence": 0 }),
        ),
        ("suggest", json!({ "replacement": "x" })),
        ("suggest", json!({ "anchor": anchor })),
        ("read", json!({ "limit": -1 })),
        ("read", json!({ "limit": 0 })),
        ("log", json!({ "limit": 0 })),
        ("edit", json!({ "edits": [] })),
        ("edit", json!({ "edits": [{ "exact": "First" }] })),
        (
            "edit",
            json!({ "edits": [{ "exact": "First", "replacement": "x", "text": "y" }] }),
        ),
        (
            "edit",
            json!({ "edits": [{ "exact": "First", "replacement": "x" }], "base": "nope" }),
        ),
        ("accept", json!({ "id": "" })),
        ("reject", json!({ "id": "abc" })),
        ("resolve", json!({ "id": " " })),
        ("resolve", json!({ "id": "0123456" })),
        ("guide", json!({ "topic": "nope" })),
    ] {
        let mut args = args;
        if tool != "guide" {
            args["path"] = json!("doc.md");
        }
        let error = client.err(tool, args.clone());
        assert_eq!(error["code"], "invalid_input", "{tool} {args}: {error}");
    }

    env.write("Changed.\n");
    let args = json!({ "path": "doc.md", "anchor": anchor, "text": "x" });
    let error = client.err("comment", args);
    assert_eq!(error["code"], "dirty_working_copy");
    // A suggestion is on the committed text.
    let args = json!({ "path": "doc.md", "anchor": anchor, "replacement": "1st" });
    client.ok("suggest", args);

    let unknown = client.exchange("tools/call", json!({ "name": "nope", "arguments": {} }));
    assert!(unknown["error"]["code"].is_i64(), "{unknown}");
    assert_eq!(env.read("comments.jsonl").lines().count(), 1);
    client.ok("status", json!({ "path": "doc.md" }));
    client.close();
}

#[test]
fn the_git_identity_notice_goes_to_stderr() {
    let env = Env::new();
    let mut client = env.serve(&[]);
    let comment = client.ok("comment", json!({ "path": "doc.md", "text": "Hi" }));
    assert_eq!(comment["author"], "Git User <git@example.com>");
    client.ok("comment", json!({ "path": "doc.md", "text": "Hi again" }));
    let stderr = client.close();
    let notice = "note: using identity \"Git User <git@example.com>\" from git config";
    assert_eq!(stderr.matches(notice).count(), 1, "{stderr}");
    assert!(env.read("config.toml").contains("git@example.com"));
}

/// The server may be started anywhere, so not where the document's repository is.
#[test]
fn the_git_identity_is_that_of_the_documents_repository() {
    let env = Env::new();
    let repo = env.tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    for args in [
        &["init", "-q"][..],
        &["config", "user.name", "Work User"],
        &["config", "user.email", "work@example.com"],
    ] {
        let mut git = Command::new("git");
        git.args(args).current_dir(&repo);
        for (name, value) in env.command(&[]).get_envs() {
            match value {
                Some(value) => git.env(name, value),
                None => git.env_remove(name),
            };
        }
        assert!(git.status().unwrap().success(), "git {args:?}");
    }
    let doc = repo.join("doc.md");
    env.cli(&["new", doc.to_str().unwrap()]);
    let config = repo.join(".verso.doc").join("config.toml");
    forget_author(&config);

    let mut client = env.serve(&[]);
    let comment = client.ok("comment", json!({ "path": doc, "text": "Hi" }));
    assert_eq!(comment["author"], "Work User <work@example.com>");
    client.close();
    let config = std::fs::read_to_string(config).unwrap();
    assert!(config.contains("work@example.com"), "{config}");
}

/// They are advertised as such, so that clients may run them without asking.
#[test]
fn read_only_tools_write_nothing() {
    let env = Env::new();
    let store = env.tmp.path().join(".verso.doc");
    // Without the state directory, writing to the index would create it.
    let home = env.tmp.path().join("home");
    std::fs::remove_dir_all(&home).unwrap();
    let files = || {
        let mut files: Vec<(PathBuf, Vec<u8>)> = std::fs::read_dir(&store)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_file())
            .map(|path| (path.clone(), std::fs::read(path).unwrap()))
            .collect();
        files.sort();
        files
    };
    let before = files();
    let mut client = env.serve(&[]);
    for tool in ["read", "status", "list_annotations", "log"] {
        client.ok(tool, json!({ "path": "doc.md" }));
    }
    client.close();
    assert_eq!(files(), before);
    assert!(!home.exists());
}

#[test]
fn reading_uncommitted_changes_writes_nothing_to_stderr() {
    let env = Env::new();
    env.write("Changed.\n");
    let mut client = env.serve(&[]);
    let document = client.ok("read", json!({ "path": "doc.md" }));
    assert_eq!(document["modified"], true);
    assert_eq!(client.close(), "");
}

#[test]
fn a_client_that_does_not_read_stderr_blocks_nothing() {
    let env = Env::new();
    // Too long to be a path, so each call warns that the index can't be updated,
    // with the path. Together that is more than a pipe holds.
    let long = "x".repeat(10_000);
    let mut command = env.command(&["mcp", "--author", "Bot <bot@example.com>"]);
    command.env("VERSO_HOME", env.tmp.path().join(&long));
    let mut client = env.serve_command(command);
    for i in 0..50 {
        // Each different: the same text twice in a millisecond is the same comment ID.
        let text = format!("Hi {i}");
        client.ok("comment", json!({ "path": "doc.md", "text": text }));
    }
    let stderr = client.close();
    assert!(stderr.matches(&long).count() > 10, "{} bytes", stderr.len());
}

#[test]
fn author_is_registered_but_not_saved() {
    let env = Env::new();
    let config = env.read("config.toml");
    let mut client = env.serve(&["--author", "Bot <bot@example.com>"]);
    let comment = client.ok("comment", json!({ "path": "doc.md", "text": "Hi" }));
    assert_eq!(comment["author"], "Bot <bot@example.com>");
    let args = json!({ "path": "doc.md", "exact": "First", "replacement": "1st" });
    let suggestion = client.ok("suggest", args);
    assert_eq!(suggestion["author"], "Bot <bot@example.com>");
    client.close();
    assert_eq!(env.read("config.toml"), config);
    assert!(env.read("contributors.jsonl").contains("bot@example.com"));

    // With an agent's name, as in the CLI.
    let mut client = env.serve(&["--agent", "claude", "--author", "Bot <bot@example.com>"]);
    let comment = client.ok("comment", json!({ "path": "doc.md", "text": "Hi" }));
    assert_eq!(comment["author"], "claude for Bot <bot@example.com>");
    client.close();
    assert_eq!(env.read("config.toml"), config);

    for malformed in [["--author", "Bot"], ["--agent", "a\nb"]] {
        let args = [&["mcp"], &malformed[..]].concat();
        let out = env.command(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{malformed:?}");
        assert!(out.stdout.is_empty());
    }
}

/// The ID is the edited email's, not the one that older versions saved.
#[test]
fn an_edited_email_is_a_new_contributor() {
    use verso_core::objects::{compute_agent_contributor_id, compute_contributor_id};
    let env = Env::new();
    let (old, new) = ("git@example.com", "new@example.com");
    let config = format!(
        "{}\n[author]\nname = \"Git User\"\nemail = {new:?}\ncontributor_id = {:?}\n",
        env.read("config.toml"),
        compute_contributor_id(old)
    );
    std::fs::write(env.store("config.toml"), config).unwrap();
    let agent = compute_agent_contributor_id(new, "claude");
    for (args, id) in [
        (&[][..], compute_contributor_id(new)),
        (&["--agent", "claude"][..], agent),
    ] {
        let mut client = env.serve(args);
        client.ok("comment", json!({ "path": "doc.md", "text": "Hi" }));
        client.close();
        let comments = env.read("comments.jsonl");
        let last: Value = serde_json::from_str(comments.lines().last().unwrap()).unwrap();
        assert_eq!(last["contributor"], id);
    }
    let old = format!("\"email\":{old:?}");
    assert_eq!(env.read("contributors.jsonl").matches(&old).count(), 1);
}

#[test]
fn concurrent_writes_are_all_kept() {
    const EACH: usize = 10;
    let env = Env::new();
    // So that both don't save an identity at first.
    env.cli(&["comment", "doc.md", "add", "first"]);
    let mut client = env.serve(&[]);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for i in 0..EACH {
                env.cli(&["comment", "doc.md", "add", &format!("cli {i}")]);
            }
        });
        // All at once, without waiting for answers.
        for i in 0..EACH {
            let arguments = json!({ "path": "doc.md", "text": format!("mcp {i}") });
            let params = json!({ "name": "comment", "arguments": arguments });
            client.send(json!({
                "jsonrpc": "2.0", "id": 100 + i, "method": "tools/call", "params": params,
            }));
        }
        for _ in 0..EACH {
            let response = client.receive();
            assert_ne!(response["result"]["isError"], true, "{response}");
        }
    });
    let list = client.ok("list_annotations", json!({ "path": "doc.md" }));
    let threads = list["threads"].as_array().unwrap();
    let texts: Vec<&str> = threads
        .iter()
        .map(|t| t["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts.len(), 1 + 2 * EACH, "{texts:?}");
    for i in 0..EACH {
        assert!(texts.contains(&format!("cli {i}").as_str()), "{texts:?}");
        assert!(texts.contains(&format!("mcp {i}").as_str()), "{texts:?}");
    }
    client.close();
}

#[test]
fn stops_when_the_client_leaves_before_the_handshake() {
    let env = Env::new();
    let out = env.command(&["mcp"]).stdin(Stdio::null()).output().unwrap();
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
}

/// With nothing but the tools' own results, and no other access to the file.
#[test]
fn reads_edits_and_lists_the_revision() {
    let env = Env::new();
    let mut client = env.serve(&[]);
    let document = client.ok("read", json!({ "path": "doc.md" }));
    let sales = token(&document, "Sales grew 40% last year.");
    let edits = json!([
        { "anchor": sales, "replacement": "Sales grew 38% last year." },
        { "exact": "- Second", "replacement": "" },
    ]);
    let args = |dry_run: bool| {
        json!({
            "path": "doc.md",
            "edits": edits,
            "message": "Correct the numbers",
            "base": document["head"],
            "dry_run": dry_run,
        })
    };

    let dry = client.ok("edit", args(true));
    assert_eq!(dry["committed"], false);
    assert_eq!(dry["rev_id"], document["head"]);
    let diff = dry["diff"].as_str().unwrap();
    assert!(diff.contains("+Sales grew 38% last year."), "{diff}");
    let log = client.ok("log", json!({ "path": "doc.md" }));
    assert_eq!(log["revisions"].as_array().unwrap().len(), 1);

    let edited = client.ok("edit", args(false));
    assert_eq!(edited["committed"], true);
    assert_eq!(
        edited["edits"][0],
        json!({ "start_line": 3, "end_line": 3 })
    );

    let log = client.ok("log", json!({ "path": "doc.md" }));
    assert_eq!(log["remaining_revisions"], 0);
    let revisions = log["revisions"].as_array().unwrap();
    assert_eq!(revisions.len(), 2);
    assert_eq!(revisions[0]["rev_id"], edited["rev_id"]);
    assert_eq!(revisions[0]["message"], "Correct the numbers");
    assert_eq!(revisions[0]["parents"], json!([document["head"]]));
    assert_eq!(revisions[0]["author"], "Git User <git@example.com>");
    assert!(revisions[0]["created_at"].is_string());
    let log = client.ok("log", json!({ "path": "doc.md", "limit": 1 }));
    assert_eq!(log["revisions"], json!([revisions[0]]));
    assert_eq!(log["remaining_revisions"], 1);

    let after = client.ok("read", json!({ "path": "doc.md" }));
    assert_eq!(after["modified"], false);
    assert_eq!(after["head"], edited["rev_id"]);
    token(&after, "Sales grew 38% last year.");
    assert_eq!(after["total_blocks"], 4);

    // `base` is no longer HEAD.
    let error = client.err("edit", args(false));
    assert_eq!(error["code"], "head_moved");
    client.close();
}

#[test]
fn edit_and_accept_list_what_they_orphan() {
    let env = Env::new();
    let mut client = env.serve(&[]);
    let mut add = |tool: &str, exact: &str, field: &str| {
        let args = json!({ "path": "doc.md", "exact": exact, field: "Something else" });
        client.ok(tool, args)["id"].clone()
    };
    let on_sales = add("comment", "grew 40%", "text");
    let on_first = add("comment", "First", "text");
    let suggestion = add("suggest", "First", "replacement");
    let orphaned = |id: &Value, exact: &str| {
        json!([{
            "id": id,
            "type": "comment",
            "old_state": "attached",
            "new_state": "orphaned",
            "exact": exact,
        }])
    };

    for dry_run in [true, false] {
        let edits = json!([{ "exact": "Sales grew 40% last year.", "replacement": "None." }]);
        let args = json!({ "path": "doc.md", "edits": edits, "dry_run": dry_run });
        let result = client.ok("edit", args);
        assert_eq!(result["anchor_changes"], orphaned(&on_sales, "grew 40%"));
    }
    // Neither the suggestion itself nor what was orphaned before.
    let accepted = client.ok("accept", json!({ "path": "doc.md", "id": suggestion }));
    assert_eq!(accepted["anchor_changes"], orphaned(&on_first, "First"));
    client.close();
}

#[test]
fn a_failed_edit_can_be_corrected_with_a_candidate() {
    let env = Env::new();
    let head = env.read("HEAD");
    let mut client = env.serve(&[]);
    let good = json!({ "exact": "The end.", "replacement": "Fin." });
    let bad = json!({ "exact": "Sales grew 45% last year", "replacement": "Sales fell." });
    let args = json!({ "path": "doc.md", "edits": [good, bad] });
    let error = client.err("edit", args);
    assert_eq!(error["code"], "edits_failed");
    let failed = error["edits"].as_array().unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["index"], 1);
    assert_eq!(failed[0]["code"], "no_match");
    let candidate = &failed[0]["candidates"][0];
    assert_eq!(candidate["text"], "Sales grew 40% last year.");
    // None were applied.
    assert_eq!(env.text(), TEXT);
    assert_eq!(env.read("HEAD"), head);

    let fixed = json!({ "anchor": candidate["token"], "replacement": "Sales fell." });
    let args = json!({ "path": "doc.md", "edits": [good, fixed] });
    assert_eq!(client.ok("edit", args)["committed"], true);
    client.close();
    let expected = "# Plan\n\nSales fell.\n\n- First\n- Second\n\nFin.\n";
    assert_eq!(env.text(), expected);
}

#[test]
fn edit_and_accept_leave_uncommitted_changes_alone() {
    let env = Env::new();
    let mut client = env.serve(&[]);
    let args = json!({ "path": "doc.md", "exact": "First", "replacement": "1st" });
    let id = client.ok("suggest", args)["id"].clone();
    let (head, comments) = (env.read("HEAD"), env.read("comments.jsonl"));
    let refused = |client: &mut Client| {
        let edits = json!([{ "exact": "The end.", "replacement": "Fin." }]);
        for (tool, args) in [
            ("edit", json!({ "path": "doc.md", "edits": edits })),
            ("accept", json!({ "path": "doc.md", "id": id })),
        ] {
            let error = client.err(tool, args);
            assert_eq!(error["code"], "dirty_working_copy", "{tool}: {error}");
            assert!(error["hint"].as_str().unwrap().contains("verso commit"));
            assert_eq!(env.read("HEAD"), head);
            assert_eq!(env.read("comments.jsonl"), comments);
        }
    };

    let unfinished = format!("{TEXT}\nUnfinished");
    env.write(&unfinished);
    refused(&mut client);
    assert_eq!(env.text(), unfinished);

    env.write(TEXT);
    let accepted = client.ok("accept", json!({ "path": "doc.md", "id": id }));
    assert_eq!(accepted["committed"], true);
    client.close();
    assert_eq!(env.text(), TEXT.replace("First", "1st"));
}

/// An asset that changed would be in the commit too.
#[test]
fn edit_and_accept_refuse_while_an_asset_has_changed() {
    let env = Env::new();
    let assets = env.tmp.path().join("assets");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("a.png"), "one").unwrap();
    let text = format!("{TEXT}\n![A](assets/a.png)\n");
    env.write(&text);
    env.cli(&["commit", "doc.md", "-m", "asset"]);
    let mut client = env.serve(&[]);
    let args = json!({ "path": "doc.md", "exact": "First", "replacement": "1st" });
    let id = client.ok("suggest", args)["id"].clone();
    std::fs::write(assets.join("a.png"), "two").unwrap();

    let head = env.read("HEAD");
    let edits = json!([{ "exact": "The end.", "replacement": "Fin." }]);
    let error = client.err("edit", json!({ "path": "doc.md", "edits": edits }));
    assert_eq!(error["code"], "dirty_working_copy");
    let error = client.err("accept", json!({ "path": "doc.md", "id": id }));
    assert_eq!(error["code"], "dirty_working_copy");
    client.close();
    assert_eq!(env.text(), text);
    assert_eq!(env.read("HEAD"), head);
}

#[test]
fn decisions_and_edits_are_by_the_given_author() {
    const BOT: &str = "Bot <bot@example.com>";
    let env = Env::new();
    // By the configured author.
    let mut client = env.serve(&[]);
    let mut suggest = |exact: &str| {
        let args = json!({ "path": "doc.md", "exact": exact, "replacement": "X" });
        client.ok("suggest", args)["id"].clone()
    };
    // The second is on the same text as the first.
    let (first, overlapping, second) = (suggest("First"), suggest("- First"), suggest("Second"));
    let comment = client.ok("comment", json!({ "path": "doc.md", "text": "Hi" }))["id"].clone();
    client.close();
    let config = env.read("config.toml");

    let mut client = env.serve(&["--author", BOT]);
    let accepted = client.ok("accept", json!({ "path": "doc.md", "id": first }));
    assert_eq!(accepted["suggestion"]["status"], "accepted");
    assert_eq!(accepted["not_applicable"], json!([overlapping]));
    let args = json!({ "path": "doc.md", "id": second, "reason": "Too short" });
    let rejected = client.ok("reject", args);
    assert_eq!(rejected["status"], "rejected");
    assert_eq!(rejected["rejection_reason"], "Too short");
    let resolved = client.ok("resolve", json!({ "path": "doc.md", "id": comment }));
    assert_eq!(resolved["status"], "resolved");
    let edits = json!([{ "exact": "The end.", "replacement": "Fin." }]);
    client.ok("edit", json!({ "path": "doc.md", "edits": edits }));

    let log = client.ok("log", json!({ "path": "doc.md", "limit": 2 }));
    assert_eq!(log["revisions"][0]["author"], BOT);
    assert_eq!(log["revisions"][1]["author"], BOT);
    assert_eq!(log["revisions"][1]["rev_id"], accepted["rev_id"]);

    // Already decided.
    let error = client.err("accept", json!({ "path": "doc.md", "id": second }));
    assert_eq!(error["code"], "not_pending");
    let error = client.err("reject", json!({ "path": "doc.md", "id": first }));
    assert_eq!(error["code"], "not_pending");
    let error = client.err("resolve", json!({ "path": "doc.md", "id": comment }));
    assert_eq!(error["code"], "not_active");
    client.close();

    let lines = |file: &str| -> Vec<Value> {
        let text = env.read(file);
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };
    let contributors = lines("contributors.jsonl");
    let bot = contributors
        .iter()
        .find(|c| c["email"] == "bot@example.com");
    let bot = &bot.unwrap()["id"];
    let records = lines("comments.jsonl");
    let latest = |id: &Value| records.iter().rev().find(|r| r["id"] == *id).unwrap();
    assert_eq!(latest(&first)["accepted_by"], *bot);
    assert_eq!(latest(&first)["applied_in_rev"], accepted["rev_id"]);
    assert_eq!(latest(&second)["rejected_by"], *bot);
    assert_eq!(latest(&comment)["resolved_by"], *bot);
    assert_eq!(env.read("config.toml"), config);
}

#[test]
fn resolve_refuses_a_reply() {
    let env = Env::new();
    let mut client = env.serve(&[]);
    let root = client.ok("comment", json!({ "path": "doc.md", "text": "Why?" }))["id"].clone();
    let args = json!({ "path": "doc.md", "text": "Because.", "reply_to": root });
    let reply = client.ok("comment", args)["id"].clone();
    let list = client.ok("list_annotations", json!({ "path": "doc.md" }));

    let error = client.err("resolve", json!({ "path": "doc.md", "id": reply }));
    assert_eq!(error["code"], "invalid_input");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains(root.as_str().unwrap()), "{message}");
    let after = client.ok("list_annotations", json!({ "path": "doc.md" }));
    assert_eq!(after, list);

    let prefix = &root.as_str().unwrap()[..8];
    client.ok("resolve", json!({ "path": "doc.md", "id": prefix }));
    let status = client.ok("status", json!({ "path": "doc.md" }));
    assert_eq!(status["open_comments"], 0);
    client.close();
}

#[test]
fn edits_and_decisions_name_the_agent() {
    let env = Env::new();
    for (args, author) in [
        (
            &["--agent", "claude"][..],
            "claude for Git User <git@example.com>",
        ),
        (
            &["--agent", "claude", "--author", "Bot <bot@example.com>"],
            "claude for Bot <bot@example.com>",
        ),
    ] {
        let mut client = env.serve(args);
        let args = json!({ "path": "doc.md", "exact": "The end", "replacement": "The end!" });
        let id = client.ok("suggest", args)["id"].clone();
        client.ok("accept", json!({ "path": "doc.md", "id": id }));
        let edits = json!([{ "exact": "The end!", "replacement": "The end" }]);
        client.ok("edit", json!({ "path": "doc.md", "edits": edits }));
        let log = client.ok("log", json!({ "path": "doc.md", "limit": 2 }));
        assert_eq!(log["revisions"][0]["author"], author);
        assert_eq!(log["revisions"][1]["author"], author);

        let args = json!({ "path": "doc.md", "exact": "First", "replacement": "1st" });
        let id = client.ok("suggest", args)["id"].clone();
        client.ok("reject", json!({ "path": "doc.md", "id": id }));
        client.close();
        let field = |file: &str, find: &dyn Fn(&Value) -> bool, name: &str| {
            let text = env.read(file);
            let records = text
                .lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap());
            records.filter(|r| find(r)).last().unwrap()[name].clone()
        };
        let by = field("comments.jsonl", &|r| r["id"] == id, "rejected_by");
        let agent = field("contributors.jsonl", &|r| r["id"] == by, "agent");
        assert_eq!(agent, "claude");
    }
}

#[test]
fn share_urls_find_documents_on_this_machine_only() {
    let env = Env::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let link = format!("{server}/d/abc123xyz456");
    let mut client = env.serve(&[]);

    for tool in ["read", "status", "list_annotations", "log"] {
        let error = client.err(tool, json!({ "path": link }));
        assert_eq!(error["code"], "not_a_document", "{error}");
        assert!(error["message"].as_str().unwrap().contains("verso pull"));
    }
    let edits = json!([{ "exact": "First", "replacement": "1st" }]);
    let error = client.err("edit", json!({ "path": link, "edits": edits }));
    assert_eq!(error["code"], "not_a_document");

    env.cli(&["remote", "doc.md", "add", "origin", &link]);
    // Any command records it in the index.
    env.cli(&["comment", "doc.md", "add", "Hi"]);
    let head = client.ok("status", json!({ "path": link }))["head"].clone();
    assert_eq!(head, env.read("HEAD").trim());
    let short = &head.as_str().unwrap()[..12];
    for suffix in [
        "/any-name".to_string(),
        "?ref=share".to_string(),
        "#comment=5a5a".to_string(),
        "/doc#revision".to_string(),
        "/doc#rev".to_string(),
        format!("/doc?rev={short}"),
        format!("/doc?rev={short}#revision"),
        format!("?ref=share&rev={}#comment=5a5a", head.as_str().unwrap()),
    ] {
        let url = format!("{link}{suffix}");
        let status = client.ok("status", json!({ "path": url }));
        assert_eq!(status["head"], head, "{suffix}");
    }

    // `read` gives the working copy, and says if that isn't the revision.
    let url = format!("{link}?rev={}", head.as_str().unwrap());
    assert_eq!(client.ok("read", json!({ "path": url }))["modified"], false);
    let committed = env.text();
    env.write(&committed.replace("The end.", "Not committed."));
    let read = client.ok("read", json!({ "path": url }));
    assert_eq!((&read["head"], &read["modified"]), (&head, &json!(true)));
    assert!(read["blocks"].to_string().contains("Not committed."));
    env.write(&committed);

    // Only `?rev=` names a revision. Other ways to are refused, even for HEAD.
    for suffix in [
        format!("?revision={short}"),
        format!("?rev={short}&revision={short}"),
        format!("#rev={short}"),
        format!("/doc#revision={short}"),
        format!("/doc#intro&rev={short}"),
        format!("/doc#intro?rev={short}"),
        format!("?rev={short}#rev=0123456789"),
    ] {
        let error = client.err("read", json!({ "path": format!("{link}{suffix}") }));
        assert_eq!(error["code"], "invalid_input", "{suffix}: {error}");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("use `?rev=<id>`"), "{suffix}: {message}");
    }

    let edited = client.ok("edit", json!({ "path": link, "edits": edits }));
    assert_eq!(edited["committed"], true);
    assert!(env.text().contains("- 1st"));

    // No longer HEAD.
    let error = client.err("read", json!({ "path": format!("{link}?rev={short}") }));
    assert_eq!(error["code"], "head_moved", "{error}");
    let before = (env.text(), env.read("HEAD"));
    let edits = json!([{ "exact": "The end.", "replacement": "Fin." }]);
    let args = json!({ "path": format!("{link}?rev={short}"), "edits": edits });
    assert_eq!(client.err("edit", args)["code"], "head_moved");
    assert_eq!((env.text(), env.read("HEAD")), before);
    for url in [
        format!("{link}?rev="),
        format!("{link}?rev=latest"),
        format!("{link}?rev={}", &short[..7]),
        format!("{link}?rev=ABCDEF0123"),
        format!("{link}?rev={}0", head.as_str().unwrap()),
        format!("{link}?rev={short}&rev={short}"),
        format!("{link}/doc/more"),
        format!("{server}/abc123xyz456"),
    ] {
        let error = client.err("read", json!({ "path": url }));
        assert_eq!(error["code"], "invalid_input", "{url}: {error}");
    }
    // Another server's document can have the same ID.
    let other = "https://other.example/d/abc123xyz456";
    let error = client.err("read", json!({ "path": other }));
    assert_eq!(error["code"], "not_a_document");
    assert!(error["message"].as_str().unwrap().contains("doc.md"));

    client.close();
    let contacted = listener.accept().map(drop).unwrap_err();
    assert_eq!(contacted.kind(), std::io::ErrorKind::WouldBlock);
}

#[test]
fn a_share_url_with_an_ambiguous_revision_is_refused() {
    use verso_core::objects::Revision;
    let env = Env::new();
    let store = verso_core::store::Store::open_for_file(&env.tmp.path().join("doc.md")).unwrap();
    let head = store.read_head().unwrap().unwrap();
    let content_hash = store.read_revision(&head).unwrap().content_hash;
    // Two messages, found by trying, that give IDs with the same first 8 characters.
    let [other, head] = ["53573", "69003"].map(|message| {
        let revision = Revision {
            rev_id: Revision::compute_id(&[], "test", Some(message), &content_hash, &[]),
            parents: Vec::new(),
            contributor: "test".to_string(),
            message: Some(message.to_string()),
            content_hash: content_hash.clone(),
            assets: Vec::new(),
            created_at: "2026-01-01T00:00:00.000Z".to_string(),
            session: None,
        };
        store.store_revision(&revision).unwrap();
        revision.rev_id
    });
    assert_eq!(other[..8], head[..8]);
    store.write_head(&head).unwrap();
    // A content blob whose name starts like that is not a revision.
    let blob = env.store(&format!("objects/{}{}", &head[..12], "0".repeat(52)));
    std::fs::write(blob, "text").unwrap();

    let link = "https://verso.example/d/abc123xyz456";
    env.cli(&["remote", "doc.md", "add", "origin", link]);
    // Any command records it in the index.
    env.cli(&["comment", "doc.md", "add", "Hi"]);
    let mut client = env.serve(&[]);
    let error = client.err(
        "read",
        json!({ "path": format!("{link}?rev={}", &head[..8]) }),
    );
    assert_eq!(error["code"], "ambiguous", "{error}");
    for rev in [&head[..12], &head] {
        let read = client.ok("read", json!({ "path": format!("{link}?rev={rev}") }));
        assert_eq!(read["head"], head);
    }
    let error = client.err("read", json!({ "path": format!("{link}?rev={other}") }));
    assert_eq!(error["code"], "head_moved", "{error}");
}

/// The names in the test directory that aren't there in every test.
fn made_files(env: &Env) -> Vec<String> {
    let entries = std::fs::read_dir(env.tmp.path()).unwrap();
    let names = entries.map(|e| e.unwrap().file_name().into_string().unwrap());
    let known = ["gitconfig", "doc.md", ".verso.doc", "home"];
    let mut names: Vec<_> = names.filter(|n| !known.contains(&n.as_str())).collect();
    names.sort();
    names
}

#[test]
fn create_writes_a_new_document() {
    let env = Env::new();
    let mut client = env.serve(&["--agent", "claude"]);
    // Not canonical, and in a directory that isn't there yet.
    let args = json!({ "path": "memos/2026/memo.md", "text": "# Memo \r\n\r\nHéllo" });
    let created = client.ok("create", args);
    let path = PathBuf::from(created["path"].as_str().unwrap());
    assert!(path.is_absolute());
    assert!(path.ends_with("memos/2026/memo.md"), "{created}");
    assert_eq!(created["created"], true);
    assert_eq!(created["modified"], false);
    assert_eq!(created["author"], "claude for Git User <git@example.com>");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "# Memo\n\nHéllo\n");

    let document = client.ok("read", json!({ "path": path }));
    assert_eq!(document["modified"], false);
    assert_eq!(document["head"], created["rev_id"]);
    let log = client.ok("log", json!({ "path": path }));
    assert_eq!(log["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(log["revisions"][0]["author"], created["author"]);
    // The other tools can go on from there.
    let edits = json!([{ "exact": "Héllo", "replacement": "Bye" }]);
    client.ok("edit", json!({ "path": path, "edits": edits }));
    client.close();
    assert!(env.cli(&["recent"]).contains("memo.md"));
}

#[test]
fn create_records_the_given_author_without_saving_it() {
    let env = Env::new();
    let mut client = env.serve(&["--author", "Bot <bot@example.com>"]);
    let created = client.ok("create", json!({ "path": "new.md", "text": "Hi" }));
    assert_eq!(created["author"], "Bot <bot@example.com>");
    client.close();
    let config = env.tmp.path().join(".verso.new/config.toml");
    let config = std::fs::read_to_string(config).unwrap();
    assert!(!config.contains("bot@example.com"), "{config}");
}

#[test]
fn create_tracks_an_existing_file_but_never_overwrites_it() {
    let env = Env::new();
    let file = env.tmp.path().join("notes.md");
    std::fs::write(&file, "# Notes\n").unwrap();
    let mut client = env.serve(&[]);
    for (text, code) in [("Other", "already_exists"), (" ", "invalid_input")] {
        let error = client.err("create", json!({ "path": "notes.md", "text": text }));
        assert_eq!(error["code"], code, "{error}");
        assert_eq!(made_files(&env), ["notes.md"]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "# Notes\n");
    }

    let tracked = client.ok("create", json!({ "path": "notes.md" }));
    assert_eq!(tracked["created"], false);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "# Notes\n");
    let document = client.ok("read", json!({ "path": "notes.md" }));
    assert_eq!(document["head"], tracked["rev_id"]);
    assert_eq!(document["modified"], false);
    client.close();
}

#[test]
fn create_leaves_an_existing_store_alone() {
    let env = Env::new();
    let (head, config) = (env.read("HEAD"), env.read("config.toml"));
    let mut client = env.serve(&[]);
    for args in [
        json!({ "path": "doc.md" }),
        json!({ "path": "doc.md", "text": "x" }),
    ] {
        let error = client.err("create", args);
        assert_eq!(error["code"], "already_exists", "{error}");
        assert_eq!(env.text(), TEXT);
    }
    // Nor does it write a file for a store that has lost its own.
    std::fs::remove_file(env.tmp.path().join("doc.md")).unwrap();
    let error = client.err("create", json!({ "path": "doc.md", "text": "x" }));
    assert_eq!(error["code"], "already_exists", "{error}");
    assert!(error["hint"].as_str().unwrap().contains("restore"));
    assert!(!env.tmp.path().join("doc.md").exists());
    client.close();
    assert_eq!((env.read("HEAD"), env.read("config.toml")), (head, config));
}

#[test]
fn create_without_an_author_leaves_nothing_behind() {
    let env = Env::new();
    std::fs::write(env.tmp.path().join("gitconfig"), "").unwrap();
    let file = env.tmp.path().join("notes.md");
    // Not canonical, so any rewrite would show.
    std::fs::write(&file, "Notes \r\n").unwrap();
    let mut client = env.serve(&["--agent", "claude"]);
    for args in [
        json!({ "path": "new.md", "text": "Hi" }),
        json!({ "path": "a/b/new.md", "text": "Hi" }),
        json!({ "path": "notes.md" }),
    ] {
        let error = client.err("create", args);
        assert_eq!(error["code"], "no_author", "{error}");
        assert!(error["hint"].as_str().unwrap().contains("--author"));
        assert_eq!(made_files(&env), ["notes.md"]);
        assert_eq!(std::fs::read(&file).unwrap(), b"Notes \r\n");
    }
    client.close();
}

#[test]
fn create_resolves_parent_directories_in_the_path() {
    let env = Env::new();
    let mut client = env.serve(&[]);
    let args = json!({ "path": "gone/../memos/new.md", "text": "Hi" });
    let created = client.ok("create", args);
    client.close();
    assert_eq!(made_files(&env), ["memos"]);
    let path = PathBuf::from(created["path"].as_str().unwrap());
    let dir = env.tmp.path().canonicalize().unwrap();
    assert_eq!(path.canonicalize().unwrap(), dir.join("memos/new.md"));
    assert!(
        !created["path"].as_str().unwrap().contains(".."),
        "{created}"
    );
}

/// `..` is the parent of what the link points to, as for the system.
#[cfg(unix)]
#[test]
fn create_follows_a_link_before_its_parent_directory() {
    let env = Env::new();
    let dir = env.tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(dir.join("real/sub")).unwrap();
    std::os::unix::fs::symlink("real/sub", dir.join("link")).unwrap();
    let mut client = env.serve(&[]);
    let created = client.ok("create", json!({ "path": "link/../new.md", "text": "Hi" }));
    client.close();
    assert_eq!(created["path"], json!(dir.join("real/new.md")));
    assert_eq!(made_files(&env), ["link", "real"]);
}

#[test]
fn create_refuses_paths_it_cannot_mean() {
    let env = Env::new();
    let mut client = env.serve(&[]);
    for path in [
        "",
        "/",
        "memos/",
        "memo",
        "memo.txt",
        ".md",
        "~/memo.md",
        "~bob/memo.md",
        "https://verso.example/d/abc.md",
        "file:///tmp/memo.md",
    ] {
        let error = client.err("create", json!({ "path": path, "text": "Hi" }));
        assert_eq!(error["code"], "invalid_input", "{path:?}: {error}");
    }
    let error = client.err("create", json!({ "path": "empty.md", "text": "\n" }));
    assert_eq!(error["code"], "invalid_input", "{error}");
    // Most likely a mistake in the path.
    let error = client.err("create", json!({ "path": "missing.md" }));
    assert_eq!(error["code"], "invalid_input", "{error}");
    assert!(error["message"].as_str().unwrap().contains("missing.md"));
    client.close();
    assert_eq!(made_files(&env), [""; 0]);
}
