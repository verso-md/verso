//! The `Sync:` line of `verso status`: whether background sync is held back,
//! why, and the command that changes it. No daemon ever runs here.

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;

const CONFIG: &str = ".verso.plan/config.toml";

/// `docs/plan.md`, and a server that nothing may connect to.
struct Env {
    tmp: tempfile::TempDir,
    server: TcpListener,
}

impl Env {
    fn new() -> Self {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        server.set_nonblocking(true).unwrap();
        let env = Env {
            tmp: tempfile::tempdir().unwrap(),
            server,
        };
        std::fs::create_dir(env.path("docs")).unwrap();
        env.ok(&["new", "plan.md"]);
        env
    }

    fn with_remote() -> Self {
        let env = Env::new();
        env.add_remote("origin");
        env
    }

    fn path(&self, path: &str) -> PathBuf {
        self.tmp.path().join(path)
    }

    fn url(&self) -> String {
        format!("http://{}", self.server.local_addr().unwrap())
    }

    fn command(&self, dir: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_verso"));
        cmd.args(args)
            .current_dir(self.path(dir))
            .env("HOME", self.tmp.path())
            .env("VERSO_HOME", self.path("home"))
            .env("VERSO_DAEMON_PORT", "0")
            .env("VERSO_AUTHOR_NAME", "Test")
            .env("VERSO_AUTHOR_EMAIL", "test@example.com")
            .env_remove("VERSO_AGENT")
            .env_remove("VERSO_SERVER");
        cmd
    }

    fn ok_in(&self, dir: &str, args: &[&str]) -> String {
        let out = self.command(dir, args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        self.ok_in("docs", args)
    }

    fn add_remote(&self, name: &str) {
        let args = ["remote", "plan.md", "add", name, &self.url(), "--doc-id"];
        self.ok(&[&args[..], &["abcdefghijkl"]].concat());
    }

    fn edit_config(&self, edit: impl FnOnce(&mut toml::Table)) {
        let path = self.path("docs").join(CONFIG);
        let mut config = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        edit(&mut config);
        std::fs::write(path, toml::to_string(&config).unwrap()).unwrap();
    }

    fn set_in_index(&self, change: &str) {
        let db = rusqlite::Connection::open(self.path("home/state.db")).unwrap();
        assert_eq!(db.execute(change, ()).unwrap(), 1);
    }

    fn line_in(&self, dir: &str, file: &str) -> String {
        let status = self.ok_in(dir, &["status", file]);
        let mut lines = status.lines().filter_map(|l| l.strip_prefix("Sync: "));
        let line = lines.next().expect(&status).to_string();
        assert_eq!(lines.next(), None, "{status}");
        assert!(!self.path("home/daemon.json").exists(), "started a daemon");
        let contacted = self.server.accept().map(|_| ());
        assert!(contacted.is_err(), "contacted the server");
        line
    }

    fn line(&self) -> String {
        self.line_in("docs", "plan.md")
    }
}

fn set_auto_push(table: &mut toml::Table, on: bool) {
    table.insert("auto_push".into(), on.into());
}

fn table<'a>(config: &'a mut toml::Table, name: &str) -> &'a mut toml::Table {
    let entry = config.entry(name).or_insert(toml::Table::new().into());
    entry.as_table_mut().unwrap()
}

const HELD: &str = "not uploading. Uploads not allowed yet; run: verso daemon allow plan.md";

#[test]
fn a_document_without_a_remote() {
    let env = Env::new();
    let expected = "not syncing. No remote. To share the document, run: verso share plan.md";
    assert_eq!(env.line(), expected);
}

/// `verso share` has to name the remote: without that it means `origin`, which
/// can be on another server.
#[test]
fn a_remote_without_a_document() {
    let env = Env::new();
    let without = |name: &str| {
        env.edit_config(|c| {
            let mut remote = toml::Table::new();
            remote.insert("url".into(), env.url().into());
            remote.insert("doc_id".into(), "".into());
            table(c, "remotes").insert(name.into(), remote.into());
        });
    };
    let expected = |name: &str, args: &str| {
        format!(
            "not syncing. The remote '{name}' has no document. \
             To share the document, run: verso share {args}"
        )
    };
    without("backup");
    assert_eq!(env.line(), expected("backup", "--remote=backup plan.md"));
    // `origin` is the one that would be synced with, whatever the other has.
    env.ok(&["remote", "plan.md", "remove", "backup"]);
    env.add_remote("backup");
    without("origin");
    assert_eq!(env.line(), expected("origin", "plan.md"));
    env.edit_config(|c| c["remotes"] = toml::Table::new().into());
    without("my backup");
    if cfg!(unix) {
        let args = "--remote='my backup' plan.md";
        assert_eq!(env.line(), expected("my backup", args));
    }
}

#[test]
fn uploads_wait_until_allowed_and_can_be_kept_local() {
    let env = Env::with_remote();
    assert_eq!(env.line(), HELD);
    env.ok(&["daemon", "allow", "plan.md"]);
    let on = format!(
        "on. While the daemon runs, it syncs the document with {}",
        env.url()
    );
    assert_eq!(env.line(), on);
    env.ok(&["daemon", "keep-local", "plan.md"]);
    let kept = "Changes made here stay on this machine, as you chose. \
                To allow uploads, run: verso daemon allow plan.md";
    assert_eq!(env.line(), format!("not uploading. {kept}"));
    // As with a remote that came with a copy: nothing is brought in either.
    env.set_in_index("UPDATE remotes SET is_set_up = 0");
    assert_eq!(env.line(), format!("not syncing. {kept}"));
}

#[test]
fn a_remote_that_was_never_used_here() {
    let env = Env::with_remote();
    env.set_in_index("DELETE FROM remotes");
    // Asking doesn't count as using it.
    for _ in 0..2 {
        let expected = format!(
            "not syncing. This machine hasn't used {} for this document before. \
             To sync with it, run: verso daemon allow plan.md",
            env.url()
        );
        assert_eq!(env.line(), expected);
    }
}

#[test]
fn an_excluded_document() {
    let env = Env::with_remote();
    let expected = "paused. Excluded from syncing. \
                    To sync it again, run: verso daemon include plan.md";
    env.ok(&["daemon", "exclude", "plan.md"]);
    assert_eq!(env.line(), expected);
    env.ok(&["daemon", "include", "plan.md"]);
    assert_eq!(env.line(), HELD);
    // As an older verso set it.
    env.edit_config(|c| drop(c.remove("sync")));
    env.set_in_index("UPDATE documents SET excluded = 1");
    assert_eq!(env.line(), expected);
}

#[test]
fn an_archived_document() {
    let env = Env::with_remote();
    env.ok(&["daemon", "exclude", "plan.md"]);
    env.set_in_index("UPDATE documents SET archived = 1");
    let expected = "not syncing. Archived. \
                    To unarchive it, open the home page with: verso open";
    assert_eq!(env.line(), expected);
}

#[test]
fn auto_push_off_for_the_document_or_the_remote() {
    let env = Env::with_remote();
    env.edit_config(|c| set_auto_push(table(c, "sync"), false));
    let expected = |who: &str, args: &str| {
        format!(
            "not uploading. {who} has auto_push = false in {CONFIG}. \
             To send changes, run: verso push {args}"
        )
    };
    // Also before the user decided about uploads: nothing waits for that.
    assert_eq!(env.line(), expected("The document", "plan.md"));
    env.ok(&["daemon", "allow", "plan.md"]);
    assert_eq!(env.line(), expected("The document", "plan.md"));

    // The remote's own setting counts for more.
    let set = |name: &str, on: bool| {
        env.edit_config(|c| set_auto_push(table(table(c, "remotes"), name), on));
    };
    set("origin", true);
    assert!(env.line().starts_with("on. "));
    env.edit_config(|c| set_auto_push(table(c, "sync"), true));
    set("origin", false);
    assert_eq!(env.line(), expected("The remote 'origin'", "plan.md"));

    // `verso push` has to be told about any other name.
    env.ok(&["remote", "plan.md", "remove", "origin"]);
    env.add_remote("backup");
    set("backup", false);
    let backup = expected("The remote 'backup'", "plan.md backup");
    assert_eq!(env.line(), backup);
}

#[cfg(unix)]
#[test]
fn the_command_works_where_status_was_run() {
    let env = Env::with_remote();
    std::fs::rename(env.path("docs"), env.path("my docs")).unwrap();
    let line = env.line_in(".", "my docs/plan.md");
    assert!(
        line.ends_with("verso daemon allow 'my docs/plan.md'"),
        "{line}"
    );
}

#[test]
fn nothing_from_the_config_reaches_the_terminal_as_it_is() {
    let env = Env::with_remote();
    let url = "https://me:secret@vso.example/\u{1b}[2J";
    env.edit_config(|c| {
        table(table(c, "remotes"), "origin").insert("url".into(), url.into());
    });
    let line = env.line();
    assert!(line.contains("vso.example"), "{line}");
    assert!(
        !line.contains('\u{1b}') && !line.contains("secret"),
        "{line}"
    );
    // Not allowed in a remote's URL, but the file can have it.
    for part in ["?token=secret", "#secret"] {
        let url = format!("https://vso.example/x{part}");
        env.edit_config(|c| {
            table(table(c, "remotes"), "origin").insert("url".into(), url.into());
        });
        let line = env.line();
        assert!(line.contains("https://vso.example/x"), "{line}");
        assert!(!line.contains("secret"), "{line}");
    }
}

/// The rest of the status is still shown.
#[test]
fn an_index_that_cant_be_read() {
    let env = Env::with_remote();
    env.set_in_index("UPDATE documents SET archived = 0");
    let db = rusqlite::Connection::open(env.path("home/state.db")).unwrap();
    db.pragma_update(None, "user_version", 9999).unwrap();
    drop(db);
    let line = env.line();
    assert!(line.starts_with("unknown ("), "{line}");
}

/// `status` fails then, as the assets can't be checked, but not before this.
#[test]
fn a_config_that_cant_be_parsed() {
    let env = Env::with_remote();
    let path = env.path("docs").join(CONFIG);
    let config = std::fs::read_to_string(&path).unwrap();
    let broken = "[remotes.backup]\nurl = \"https://me:secret@vso.example\n";
    std::fs::write(&path, format!("{config}\n{broken}")).unwrap();
    let out = env
        .command("docs", &["status", "plan.md"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let line = stdout.lines().find(|l| l.starts_with("Sync: "));
    let expected = "Sync: unknown (failed to parse config.toml)";
    assert_eq!(line, Some(expected), "{stdout}");
}
