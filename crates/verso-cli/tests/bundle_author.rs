//! A bundle doesn't carry its sender's `[author]`, so what the recipient commits
//! is recorded as theirs (spec §22.5 and §22.6).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// `examples/demo`, packed by a version that included `[author]`: Alice Example.
const OLD_BUNDLE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/demo-pre-613.verso"
);

const BOB: &str = "Bob <bob@example.com>";

/// `alice/doc.md`, committed by Alice, and an empty directory `bob`.
struct Env {
    tmp: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let env = Env {
            tmp: tempfile::tempdir().unwrap(),
        };
        for dir in ["alice", "bob", "home"] {
            std::fs::create_dir(env.path(dir)).unwrap();
        }
        std::fs::write(env.path("alice/doc.md"), "one\n").unwrap();
        env.ok("Alice", &["new", "alice/doc.md"]);
        assert!(env.config("alice/.verso.doc").contains("Alice"));
        env
    }

    fn path(&self, path: &str) -> PathBuf {
        self.tmp.path().join(path)
    }

    fn config(&self, store: &str) -> String {
        std::fs::read_to_string(self.path(store).join("config.toml")).unwrap()
    }

    /// `verso` for someone without any identity.
    fn verso(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_verso"));
        cmd.args(args)
            .current_dir(self.tmp.path())
            .env("HOME", self.path("home"))
            .env("VERSO_HOME", self.path("home"))
            .env("VERSO_DAEMON_PORT", "0")
            .env("GIT_CONFIG_GLOBAL", self.path("home/.gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CEILING_DIRECTORIES", self.tmp.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_CONFIG")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("VERSO_AUTHOR_NAME")
            .env_remove("VERSO_AUTHOR_EMAIL")
            .env_remove("VERSO_AGENT");
        cmd
    }

    fn verso_as(&self, name: &str, args: &[&str]) -> Command {
        let mut cmd = self.verso(args);
        let email = format!("{}@example.com", name.to_lowercase());
        cmd.env("VERSO_AUTHOR_NAME", name)
            .env("VERSO_AUTHOR_EMAIL", email);
        cmd
    }

    fn ok(&self, name: &str, args: &[&str]) -> Output {
        succeed(&mut self.verso_as(name, args))
    }

    /// Pack Alice's document as `bob/doc.verso`.
    fn send(&self) {
        let args = ["pack", "alice/doc.md", "--output", "bob/doc.verso"];
        self.ok("Alice", &args);
    }

    /// Bob edits and commits `doc`. Returns the log's entry for that.
    fn commit_as_bob(&self, doc: &str) -> String {
        let text = std::fs::read_to_string(self.path(doc)).unwrap();
        std::fs::write(self.path(doc), text + "\nmore\n").unwrap();
        self.ok("Bob", &["commit", "-m", "by bob", doc]);
        self.ok("Bob", &["validate", doc]);
        let log = self.ok("Bob", &["log", doc, "--limit", "1"]);
        String::from_utf8(log.stdout).unwrap()
    }
}

fn succeed(cmd: &mut Command) -> Output {
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{cmd:?}: {}", stderr(&out));
    out
}

fn stderr(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).unwrap()
}

/// `config.toml` of a bundle.
fn packed_config(bundle: &Path) -> String {
    let tar = zstd::decode_all(std::fs::File::open(bundle).unwrap()).unwrap();
    for entry in tar::Archive::new(&tar[..]).entries().unwrap() {
        let mut entry = entry.unwrap();
        if entry.path().unwrap() == Path::new("config.toml") {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut entry, &mut text).unwrap();
            return text;
        }
    }
    panic!("no config.toml in {}", bundle.display());
}

#[test]
fn pack_leaves_out_only_the_author() {
    let env = Env::new();
    let before = "# Ours\nspec_version = \"1.0\"\n\n";
    let after = "[merge]\nauto_resolve = false # by hand\n\n[x-team]\nowner = \"docs\"\n";
    let author = "[author]\nname = \"Alice\"\nemail = \"alice@example.com\"\nx-a = 1\n\n";
    let text = format!("{before}{author}{after}");
    std::fs::write(env.path("alice/.verso.doc/config.toml"), &text).unwrap();
    env.send();
    let packed = packed_config(&env.path("bob/doc.verso"));
    assert_eq!(packed, format!("{before}{after}"));
    assert_eq!(env.config("alice/.verso.doc"), text);
}

/// Without knowing where `[author]` is, it can't be left out.
#[test]
fn pack_fails_if_the_config_is_not_toml() {
    let env = Env::new();
    std::fs::write(env.path("alice/.verso.doc/config.toml"), "[author\n").unwrap();
    let args = ["pack", "alice/doc.md", "--output", "bob/doc.verso"];
    let out = env.verso_as("Alice", &args).output().unwrap();
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("failed to parse config.toml"), "{err}");
    assert_eq!(std::fs::read_dir(env.path("bob")).unwrap().count(), 0);
}

#[test]
fn the_recipients_revisions_are_theirs() {
    let env = Env::new();
    env.send();
    std::fs::copy(OLD_BUNDLE, env.path("bob/demo.verso")).unwrap();
    let old = packed_config(&env.path("bob/demo.verso"));
    assert!(old.contains("[author]"), "{old}");

    for stem in ["doc", "demo"] {
        let bundle = format!("bob/{stem}.verso");
        let err = stderr(&env.ok("Bob", &["unpack", &bundle]));
        let config = env.config(&format!("bob/.verso.{stem}"));
        assert!(!config.contains("[author]"), "{config}");
        let note = format!(
            "the next commit will be by {BOB} (from VERSO_AUTHOR_NAME and VERSO_AUTHOR_EMAIL)"
        );
        assert!(err.contains(&note), "{err}");
        let log = env.commit_as_bob(&format!("bob/{stem}.md"));
        assert!(log.contains(BOB) && !log.contains("Alice"), "{log}");
    }
}

#[test]
fn a_forced_unpack_keeps_the_author_of_the_replaced_store() {
    let own = "[author]\nname = \"Work Bob\"\nemail = \"bob@work.example\"\n";
    let half = "[author]\nemail = \"bob@work.example\"\n";
    let valid = "spec_version = \"1.0\"\n";
    for (old_config, is_kept) in [
        (format!("{valid}\n{own}"), true),
        (valid.to_string(), false),
        (format!("{valid}\n{half}"), false),
        ("not TOML".to_string(), false),
    ] {
        for is_old_bundle in [false, true] {
            let env = Env::new();
            env.send();
            if is_old_bundle {
                std::fs::copy(OLD_BUNDLE, env.path("bob/doc.verso")).unwrap();
            }
            let doc = env.path("bob/doc.md");
            std::fs::write(&doc, "mine\n").unwrap();
            env.ok("Bob", &["new", "bob/doc.md"]);
            std::fs::write(env.path("bob/.verso.doc/config.toml"), &old_config).unwrap();
            std::fs::remove_file(&doc).unwrap();

            let out = env.ok("Bob", &["unpack", "--force", "bob/doc.verso"]);
            let (config, err) = (env.config("bob/.verso.doc"), stderr(&out));
            assert_eq!(config.contains(own), is_kept, "{old_config}: {config}");
            assert_eq!(config.contains("[author]"), is_kept, "{config}");
            assert!(!config.contains("Alice"), "{config}");
            let expected = match is_kept {
                true => "Work Bob <bob@work.example>",
                false => BOB,
            };
            assert!(
                err.contains(&format!("will be by {expected} (from")),
                "{err}"
            );
            let log = env.commit_as_bob("bob/doc.md");
            assert!(log.contains(expected), "{log}");
        }
    }
}

#[test]
fn unpack_says_who_commits_and_how_to_change_it() {
    let env = Env::new();
    env.send();
    let config = Path::new("bob/.verso.doc").join("config.toml");
    let config = config.display();
    let unpack = ["unpack", "--force", "bob/doc.verso"];

    let err = stderr(&succeed(&mut env.verso(&unpack)));
    assert!(err.contains("can't commit to this document yet"), "{err}");
    assert!(err.contains("author identity not configured"), "{err}");

    let git = "[user]\n\tname = Git Bob\n\temail = git@example.com\n";
    std::fs::write(env.path("home/.gitconfig"), git).unwrap();
    let err = stderr(&succeed(&mut env.verso(&unpack)));
    let by = "by Git Bob <git@example.com> (from git config)";
    assert!(err.contains(by), "{err}");
    let hint = format!("add an [author] with name and email to {config}\n");
    assert!(err.contains(&hint), "{err}");

    let user = "[author]\nname = \"User Bob\"\nemail = \"user@example.com\"\n";
    std::fs::write(env.path("home/config.toml"), user).unwrap();
    let err = stderr(&succeed(&mut env.verso(&unpack)));
    let by = "by User Bob <user@example.com> (from ~/.verso/config.toml)";
    assert!(err.contains(by), "{err}");

    let mut as_agent = env.verso_as("Bob", &unpack);
    let err = stderr(&succeed(as_agent.env("VERSO_AGENT", "claude")));
    assert!(err.contains(&format!("by claude for {BOB} (from")), "{err}");

    // The first commit saves the author and their ID.
    env.commit_as_bob("bob/doc.md");
    let err = stderr(&succeed(&mut env.verso(&unpack)));
    assert!(err.contains(&format!("by {BOB} (from {config})")), "{err}");
    assert!(err.contains("and remove contributor_id\n"), "{err}");

    let quiet = env.ok("Bob", &["unpack", "--force", "--quiet", "bob/doc.verso"]);
    assert_eq!(stderr(&quiet), "");
}

#[test]
fn a_bundle_without_an_author_can_be_merged() {
    let env = Env::new();
    env.send();
    env.ok("Bob", &["unpack", "bob/doc.verso"]);
    env.commit_as_bob("bob/doc.md");
    let pack = ["pack", "bob/doc.md", "--output", "from-bob.verso"];
    env.ok("Bob", &pack);
    let packed = packed_config(&env.path("from-bob.verso"));
    assert!(!packed.contains("[author]"), "{packed}");

    let config = env.config("alice/.verso.doc");
    env.ok(
        "Alice",
        &["merge", "alice/doc.md", "--from", "from-bob.verso"],
    );
    assert_eq!(env.config("alice/.verso.doc"), config);
    let log = env.ok("Alice", &["log", "alice/doc.md"]);
    let log = String::from_utf8(log.stdout).unwrap();
    assert!(log.contains(BOB) && log.contains("Alice <"), "{log}");
}
