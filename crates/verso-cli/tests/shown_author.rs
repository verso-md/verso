//! Commands show who they record a revision as, and warn if the author saved in
//! the document isn't the one the user would otherwise be.

use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const ALICE: &str = "Alice <alice@example.com>";
const CONFIG: &str = ".verso.plan/config.toml";

/// `alice/plan.md`, by Alice, and `bob`, a copy of that directory with its
/// store, as from git.
struct Env {
    tmp: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let env = Env {
            tmp: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(env.path("alice")).unwrap();
        std::fs::create_dir(env.path("home")).unwrap();
        std::fs::write(env.path("alice/plan.md"), "one\n").unwrap();
        env.ok(&mut env.verso("Alice", "alice", &["new", "plan.md"]));
        copy_dir(&env.path("alice"), &env.path("bob"));
        env
    }

    fn path(&self, path: &str) -> PathBuf {
        self.tmp.path().join(path)
    }

    /// `verso`, for someone without any identity.
    fn verso_as_nobody(&self, dir: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_verso"));
        cmd.args(args)
            .current_dir(self.path(dir))
            .stdin(Stdio::null())
            .env("HOME", self.path("home"))
            .env("VERSO_HOME", self.path("home"))
            .env("VERSO_DAEMON_PORT", "0")
            .env("GIT_CONFIG_GLOBAL", self.path("home/.gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CEILING_DIRECTORIES", self.tmp.path());
        for name in [
            "GIT_DIR",
            "GIT_CONFIG",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
            "XDG_CONFIG_HOME",
            "VERSO_AUTHOR_NAME",
            "VERSO_AUTHOR_EMAIL",
            "VERSO_AGENT",
            "VERSO_SERVER",
        ] {
            cmd.env_remove(name);
        }
        cmd
    }

    fn verso(&self, name: &str, dir: &str, args: &[&str]) -> Command {
        let mut cmd = self.verso_as_nobody(dir, args);
        cmd.env("VERSO_AUTHOR_NAME", name).env(
            "VERSO_AUTHOR_EMAIL",
            format!("{}@example.com", name.to_lowercase()),
        );
        cmd
    }

    fn ok(&self, cmd: &mut Command) -> (String, String) {
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{cmd:?}: {}", output(&out).1);
        output(&out)
    }

    fn edit(&self, dir: &str) {
        let path = self.path(dir).join("plan.md");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, text + "\nmore\n").unwrap();
    }

    fn head(&self, dir: &str) -> String {
        std::fs::read_to_string(self.path(dir).join(".verso.plan/HEAD")).unwrap()
    }

    fn forget_author(&self, dir: &str) {
        let path = self.path(dir).join(CONFIG);
        let mut config: toml::Table =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config.remove("author").unwrap();
        std::fs::write(path, toml::to_string(&config).unwrap()).unwrap();
    }
}

fn copy_dir(from: &PathBuf, to: &PathBuf) {
    std::fs::create_dir(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

fn output(out: &Output) -> (String, String) {
    let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).unwrap();
    (text(&out.stdout), text(&out.stderr))
}

/// Exactly one warning, with both emails and how to change the author.
fn assert_warned(stderr: &str) {
    assert_eq!(
        stderr.matches("warning: the author saved").count(),
        1,
        "{stderr}"
    );
    for part in [
        ALICE,
        "\"Bob <bob@example.com>\" (from VERSO_AUTHOR_NAME and VERSO_AUTHOR_EMAIL)",
        "bob/plan.md set author 'Bob <bob@example.com>'`",
    ] {
        assert!(stderr.contains(part), "{part}: {stderr}");
    }
}

#[test]
fn bob_is_warned_in_a_copy_of_alices_store() {
    let env = Env::new();
    env.edit("bob");
    let before = env.head("bob");

    // Before anything is recorded.
    let (stdout, stderr) = env.ok(&mut env.verso("Bob", "bob", &["status"]));
    assert_warned(&stderr);
    let line = format!("Next commit as: {ALICE} (from {CONFIG})\n");
    assert!(stdout.contains(&line), "{stdout}");
    assert_eq!(env.head("bob"), before);

    // The write still goes through.
    let (stdout, stderr) = env.ok(&mut env.verso("Bob", "bob", &["commit", "-m", "edit"]));
    assert_warned(&stderr);
    assert!(
        stdout.ends_with(&format!("] edit (as {ALICE})\n")),
        "{stdout}"
    );
    assert_ne!(env.head("bob"), before);

    // Nothing is recorded, so there is nothing to warn about.
    let (stdout, stderr) = env.ok(&mut env.verso("Bob", "bob", &["commit", "-m", "again"]));
    assert_eq!((stdout.as_str(), stderr.as_str()), ("no changes\n", ""));
}

/// The warning can't be written while the pipe is full, so the commit waits for
/// that, and must not have recorded anything by then.
#[cfg(unix)]
#[test]
fn the_warning_comes_before_the_revision() {
    use std::io::Read;
    let env = Env::new();
    env.edit("bob");
    let before = env.head("bob");
    let (mut stderr, writer) = std::io::pipe().unwrap();
    let mut filler = writer.try_clone().unwrap();
    let filling = std::thread::spawn(move || filler.write_all(&[b'.'; 1 << 20]).unwrap());
    std::thread::sleep(std::time::Duration::from_millis(200));

    let mut cmd = env.verso("Bob", "bob", &["commit", "-m", "edit"]);
    let mut child = cmd.stdout(Stdio::null()).stderr(writer).spawn().unwrap();
    // Also closes this process's copy of the pipe.
    drop(cmd);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert!(child.try_wait().unwrap().is_none());
    assert_eq!(env.head("bob"), before);

    let mut text = String::new();
    stderr.read_to_string(&mut text).unwrap();
    filling.join().unwrap();
    // The two were written at the same time.
    let text = text.replace('.', "");
    assert!(child.wait().unwrap().success());
    assert!(text.contains("warning: the author saved"));
    assert_ne!(env.head("bob"), before);
}

/// The path in the warning can be used from any directory.
#[test]
fn the_warning_has_the_full_path_of_the_config() {
    let env = Env::new();
    let (_, stderr) = env.ok(&mut env.verso("Bob", ".", &["status", "bob/plan.md"]));
    assert_warned(&stderr);
    let start = "warning: the author saved in ";
    let line = stderr.lines().find_map(|l| l.strip_prefix(start)).unwrap();
    let path = std::path::Path::new(line.split(" is \"").next().unwrap());
    assert!(path.is_absolute(), "{stderr}");
    let config = env.path("bob").join(CONFIG);
    assert_eq!(path.canonicalize().unwrap(), config.canonicalize().unwrap());
}

#[test]
fn the_author_follows_the_first_line_of_the_message() {
    let env = Env::new();
    env.edit("alice");
    let args = ["commit", "-m", "subject\n\nbody"];
    let (stdout, _) = env.ok(&mut env.verso("Alice", "alice", &args));
    let expected = format!("] subject (as {ALICE})\n\nbody\n");
    assert!(stdout.ends_with(&expected), "{stdout}");
}

#[test]
fn every_kind_of_write_warns_once() {
    let env = Env::new();
    let run = |args: &[&str]| {
        let (stdout, stderr) = env.ok(&mut env.verso("Bob", "bob", args));
        assert_warned(&stderr);
        stdout
    };
    run(&["comment", "add", "hi"]);
    run(&["suggest", "create", "--line", "1", "two"]);
    let (list, _) = env.ok(&mut env.verso("Bob", "bob", &["suggest", "list"]));
    let is_id = |word: &&str| word.len() >= 8 && word.chars().all(|c| c.is_ascii_hexdigit());
    let words = |c: char| !c.is_ascii_alphanumeric();
    let id = list.split(words).find(is_id).expect(&list);
    // It records who accepted the suggestion and who the commit is by.
    let stdout = run(&["suggest", "apply", id, "--commit"]);
    assert!(stdout.contains(&format!("(as {ALICE})")), "{stdout}");

    let edits = env.path("edits.json");
    std::fs::write(&edits, r#"[{"exact": "two", "replacement": "three"}]"#).unwrap();
    let edits = edits.to_str().unwrap();
    let before = env.head("bob");
    run(&["apply", edits, "--dry-run"]);
    assert_eq!(env.head("bob"), before);
    // The JSON has nothing else around it.
    let stdout = run(&["apply", edits, "--json"]);
    let applied: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(applied["committed"], true);
}

#[test]
fn quiet_leaves_stdout_empty_but_still_warns() {
    let env = Env::new();
    env.edit("bob");
    let args = ["--quiet", "commit", "-m", "edit"];
    let (stdout, stderr) = env.ok(&mut env.verso("Bob", "bob", &args));
    assert_eq!(stdout, "");
    assert_warned(&stderr);
}

#[test]
fn no_warning_if_the_emails_are_the_same_or_nothing_else_gives_one() {
    let env = Env::new();
    let commit = ["commit", "-m", "edit"];
    // The name and the case of the email don't matter.
    let mut same = env.verso("Alice", "alice", &commit);
    same.env("VERSO_AUTHOR_NAME", "Alice Author")
        .env("VERSO_AUTHOR_EMAIL", "ALICE@example.com");
    for mut cmd in [same, env.verso_as_nobody("alice", &commit)] {
        env.edit("alice");
        assert_eq!(env.ok(&mut cmd).1, "");
    }
    assert_eq!(env.ok(&mut env.verso_as_nobody("alice", &["status"])).1, "");
}

#[test]
fn no_warning_without_a_saved_author() {
    let env = Env::new();
    env.forget_author("bob");
    env.edit("bob");
    let (stdout, stderr) = env.ok(&mut env.verso("Bob", "bob", &["status"]));
    assert_eq!(stderr, "");
    let line =
        "Next commit as: Bob <bob@example.com> (from VERSO_AUTHOR_NAME and VERSO_AUTHOR_EMAIL)\n";
    assert!(stdout.contains(line), "{stdout}");
    let (stdout, stderr) = env.ok(&mut env.verso("Bob", "bob", &["commit", "-m", "edit"]));
    assert_eq!(stderr, "");
    assert!(
        stdout.ends_with("] edit (as Bob <bob@example.com>)\n"),
        "{stdout}"
    );
}

#[test]
fn status_works_without_an_author() {
    let env = Env::new();
    env.forget_author("bob");
    let (stdout, stderr) = env.ok(&mut env.verso_as_nobody("bob", &["status"]));
    assert_eq!(stderr, "");
    let line = "Next commit as: (none: author identity not configured";
    assert!(stdout.contains(line), "{stdout}");
    assert!(stdout.contains("Suggestions: 0 pending"), "{stdout}");
}

#[test]
fn an_agent_is_shown_with_the_person() {
    let env = Env::new();
    env.edit("alice");
    let by = format!("claude for {ALICE}");
    let args = ["--agent", "claude", "status"];
    let (stdout, _) = env.ok(&mut env.verso("Alice", "alice", &args));
    assert!(
        stdout.contains(&format!("Next commit as: {by} (from")),
        "{stdout}"
    );
    let args = ["--agent", "claude", "commit", "-m", "edit"];
    let (stdout, _) = env.ok(&mut env.verso("Alice", "alice", &args));
    assert!(stdout.ends_with(&format!("] edit (as {by})\n")), "{stdout}");
}

/// Whatever is in the name and the path.
#[cfg(unix)]
#[test]
fn the_command_in_the_warning_sets_the_usual_author() {
    let env = Env::new();
    std::fs::rename(env.path("bob"), env.path("bob's $(x)")).unwrap();
    let bin = std::path::Path::new(env!("CARGO_BIN_EXE_verso"));
    let bin = bin.parent().unwrap().to_str().unwrap();
    for (name, saved) in [
        ("O'Neil $(id) `id`", "O'Neil $(id) `id`"),
        ("Al <Ops>", "Al <Ops>"),
        ("A <b", "A <b"),
        ("-x", "-x"),
    ] {
        let as_usual = |cmd: &mut Command| {
            cmd.env("VERSO_AUTHOR_NAME", name);
            env.ok(cmd.env("VERSO_AUTHOR_EMAIL", "usual@example.com"))
        };
        let dir = "bob's $(x)";
        let set = ["config", "set", "author", ALICE];
        env.ok(&mut env.verso_as_nobody(dir, &set));
        let (_, stderr) = as_usual(&mut env.verso_as_nobody(dir, &["status"]));
        let (_, command) = stderr.split_once("run `").unwrap();
        let command = command.trim_end().strip_suffix('`').unwrap();

        // In another directory, as the user can be.
        let mut sh = Command::new("sh");
        let path = format!("{bin}:{}", std::env::var("PATH").unwrap());
        sh.args(["-c", command])
            .current_dir(env.path("home"))
            .env("PATH", path)
            .env("HOME", env.path("home"))
            .env("VERSO_HOME", env.path("home"));
        env.ok(&mut sh);
        let config = std::fs::read_to_string(env.path(dir).join(CONFIG)).unwrap();
        let config: toml::Table = toml::from_str(&config).unwrap();
        assert_eq!(config["author"]["name"].as_str(), Some(saved), "{command}");
        assert_eq!(
            config["author"]["email"].as_str(),
            Some("usual@example.com")
        );
    }
}

/// The command is then one to fill in, which is refused as it is.
#[test]
fn a_usual_author_that_cant_be_saved_isnt_in_the_command() {
    let env = Env::new();
    for (name, email) in [
        (" ", "bob@example.com"),
        ("Bob", "bob"),
        ("B\nob", "bob@x.org"),
    ] {
        let mut cmd = env.verso_as_nobody("bob", &["status"]);
        cmd.env("VERSO_AUTHOR_NAME", name);
        let (_, stderr) = env.ok(cmd.env("VERSO_AUTHOR_EMAIL", email));
        let hint = "set author 'Name <email>'` with the name and email you want\n";
        assert!(stderr.ends_with(hint), "{stderr}");
    }
}

/// The saved author is valid, so an invalid user config doesn't stop a write.
#[test]
fn an_invalid_user_config_stops_nothing() {
    let env = Env::new();
    std::fs::write(env.path("home/config.toml"), "[author\n").unwrap();
    env.edit("alice");
    let (stdout, stderr) = env.ok(&mut env.verso_as_nobody("alice", &["commit", "-m", "edit"]));
    assert!(stdout.contains("] edit (as "), "{stdout}");
    assert!(stderr.contains("could not check whether"), "{stderr}");
    assert!(stderr.contains("invalid user config"), "{stderr}");
}

/// Unlike without git, it isn't known then whether there is another author.
#[test]
fn an_invalid_git_config_warns_only_about_a_saved_author() {
    let env = Env::new();
    std::fs::write(env.path("home/.gitconfig"), "[user\n").unwrap();
    env.edit("alice");
    let commit = ["commit", "-m", "edit"];
    let (stdout, stderr) = env.ok(&mut env.verso_as_nobody("alice", &commit));
    assert!(stdout.contains("] edit (as "), "{stdout}");
    assert!(stderr.contains("could not check whether"), "{stderr}");
    assert!(stderr.contains("git config failed: "), "{stderr}");

    // Git isn't asked if something before it gives an author.
    env.edit("alice");
    let (_, stderr) = env.ok(&mut env.verso("Alice", "alice", &commit));
    assert_eq!(stderr, "");

    // Without a saved author, it counts as having none, as before.
    env.forget_author("bob");
    let (stdout, stderr) = env.ok(&mut env.verso_as_nobody("bob", &["status"]));
    assert_eq!(stderr, "");
    assert!(
        stdout.contains("(none: author identity not configured"),
        "{stdout}"
    );
}

/// The results of an MCP session that calls `tools`, and its stderr.
fn mcp(mut cmd: Command, tools: &[(&str, Value)]) -> (Vec<Value>, String) {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut messages = vec![
        json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": { "name": "test", "version": "1" } } }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    ];
    for (i, (name, arguments)) in tools.iter().enumerate() {
        messages.push(
            json!({ "jsonrpc": "2.0", "id": i + 1, "method": "tools/call",
            "params": { "name": name, "arguments": arguments } }),
        );
    }
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut results = vec![Value::Null; tools.len()];
    for message in messages {
        writeln!(stdin, "{message}").unwrap();
        let Some(id) = message["id"].as_u64() else {
            continue;
        };
        // One at a time: calls sent together may run in any order.
        let mut line = String::new();
        std::io::BufRead::read_line(&mut stdout, &mut line).unwrap();
        let answer: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(answer["id"], id);
        if id > 0 {
            results[id as usize - 1] = answer["result"]["structuredContent"].clone();
        }
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    (results, output(&out).1)
}

#[test]
fn mcp_writes_warn_in_the_result_and_on_stderr() {
    let env = Env::new();
    let edit = json!({ "path": "plan.md", "edits": [{ "exact": "one", "replacement": "two" }] });
    let mut dry_run = edit.clone();
    dry_run["dry_run"] = json!(true);
    let tools = [
        ("edit", dry_run),
        ("edit", edit),
        ("comment", json!({ "path": "plan.md", "text": "Hi" })),
        ("read", json!({ "path": "plan.md" })),
    ];
    let (results, stderr) = mcp(env.verso("Bob", "bob", &["mcp"]), &tools);
    assert_eq!(results[0]["committed"], false);
    assert_eq!(results[1]["committed"], true);
    for result in &results[..3] {
        let warning = result["author_warning"].as_str().unwrap();
        assert!(warning.contains(ALICE), "{warning}");
        assert!(warning.contains("bob@example.com"), "{warning}");
    }
    assert!(results[3].get("author_warning").is_none());
    assert_eq!(stderr.matches("warning: the author saved").count(), 3);

    // Not if the author was given for the session, or is the usual one.
    let bot = ["mcp", "--author", "Bot <bot@example.com>"];
    for (name, dir, args) in [("Bob", "bob", &bot[..]), ("Alice", "alice", &["mcp"])] {
        let env = Env::new();
        let (results, stderr) = mcp(env.verso(name, dir, args), &tools);
        assert_eq!(results[1]["committed"], true);
        assert!(results[1].get("author_warning").is_none());
        assert_eq!(stderr, "");
    }
}

/// That is how to confirm a deliberate difference.
#[test]
fn a_rule_that_gives_the_saved_author_silences_the_warning() {
    let env = Env::new();
    let set_rule = |email: &str| {
        let path = env.path("bob");
        let rule = format!(
            "[[author_rules]]\npath = '{}'\nname = \"Rule\"\nemail = \"{email}\"\n\
             [author]\nname = \"Bob\"\nemail = \"bob@example.com\"\n",
            path.display()
        );
        std::fs::write(env.path("home/config.toml"), rule).unwrap();
    };
    let status = |cmd: &mut Command| env.ok(cmd.args(["status"])).1;

    set_rule("ALICE@example.com");
    // Also if the environment has another author, which comes before the rule.
    assert_eq!(status(&mut env.verso("Bob", "bob", &[])), "");
    assert_eq!(status(&mut env.verso_as_nobody("bob", &[])), "");
    let comment = [("comment", json!({ "path": "plan.md", "text": "Hi" }))];
    let (results, stderr) = mcp(env.verso("Bob", "bob", &["mcp"]), &comment);
    assert!(results[0]["id"].is_string(), "{results:?}");
    assert!(results[0].get("author_warning").is_none());
    assert_eq!(stderr, "");
    // The rule isn't for this document.
    assert_warned_from(&status(&mut env.verso("Bob", "alice", &[])), "VERSO_AUTHOR");

    // A rule for someone else doesn't confirm the saved author.
    set_rule("carol@example.com");
    assert_warned_from(
        &status(&mut env.verso("Bob", "bob", &[])),
        "bob@example.com>\" (from VERSO_AUTHOR",
    );
    let from_rule = "\"Rule <carol@example.com>\" (from author_rules \"";
    assert_warned_from(&status(&mut env.verso_as_nobody("bob", &[])), from_rule);
}

fn assert_warned_from(stderr: &str, other: &str) {
    let warnings = stderr.matches("warning: the author saved").count();
    assert!(warnings == 1 && stderr.contains(other), "{stderr}");
}
