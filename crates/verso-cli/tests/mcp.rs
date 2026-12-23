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
            "guide",
            "read",
            "status",
            "comment",
            "suggest",
            "list_annotations"
        ]
    );
    for tool in tools {
        let writes = ["comment", "suggest"].contains(&tool["name"].as_str().unwrap());
        assert_eq!(tool["annotations"]["readOnlyHint"], !writes, "{tool}");
        let says_local = tool["description"].as_str().unwrap().contains("verso push");
        assert_eq!(says_local, writes, "{tool}");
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
    // No tool changes the document.
    let text = std::fs::read_to_string(env.tmp.path().join("doc.md")).unwrap();
    assert_eq!(text, TEXT);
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
        for tool in ["read", "status", "list_annotations"] {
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
    for tool in ["read", "status", "list_annotations"] {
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
