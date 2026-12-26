//! After the email in a document's `[author]` is edited, what is written is by
//! the new email's contributor, and the old one's record stays as it was.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use verso_core::objects::{compute_agent_contributor_id, compute_contributor_id};

const OLD: &str = "alice@old.example";
const NEW: &str = "alice@new.example";

struct Env {
    tmp: tempfile::TempDir,
}

impl Env {
    /// `doc.md`, committed by Alice with her old email.
    fn new() -> Self {
        let env = Env {
            tmp: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(env.path("bob")).unwrap();
        std::fs::write(env.path("doc.md"), "one\n").unwrap();
        env.ok(&["new", "doc.md"]);
        env
    }

    fn path(&self, path: &str) -> PathBuf {
        self.tmp.path().join(path)
    }

    /// `verso`, with the old email in the environment.
    fn verso(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_verso"));
        cmd.args(args)
            .current_dir(self.tmp.path())
            .env("HOME", self.path("home"))
            .env("VERSO_HOME", self.path("home"))
            .env("VERSO_DAEMON_PORT", "0")
            .env("GIT_CONFIG_GLOBAL", self.path("none"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CEILING_DIRECTORIES", self.tmp.path())
            .env("VERSO_AUTHOR_NAME", "Alice")
            .env("VERSO_AUTHOR_EMAIL", OLD)
            .env_remove("VERSO_AGENT");
        for name in ["GIT_DIR", "GIT_CONFIG", "GIT_CONFIG_COUNT"] {
            cmd.env_remove(name);
        }
        cmd
    }

    fn ok(&self, args: &[&str]) -> String {
        succeed(self.verso(args).output().unwrap())
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.path(".verso.doc").join(file)).unwrap()
    }

    /// Put `email` in `[author]`, with the old email's ID as older versions
    /// saved it.
    fn edit_email(&self, email: &str) {
        let id = compute_contributor_id(OLD);
        let config = self.read("config.toml");
        assert!(!config.contains("contributor_id"), "{config}");
        let old = format!("email = {OLD:?}\n");
        assert!(config.contains(&old), "{config}");
        let new = format!("email = {email:?}\ncontributor_id = {id:?}\n");
        let path = self.path(".verso.doc/config.toml");
        std::fs::write(path, config.replace(&old, &new)).unwrap();
    }

    fn commit(&self, args: &[&str]) -> String {
        let text = std::fs::read_to_string(self.path("doc.md")).unwrap();
        std::fs::write(self.path("doc.md"), text + "\nmore\n").unwrap();
        self.ok(&[&["commit", "doc.md", "-m", "x"], args].concat());
        let head = self.read(&format!("objects/{}", self.read("HEAD").trim()));
        let line = head.lines().find_map(|l| l.strip_prefix("contributor:"));
        line.unwrap().trim().to_string()
    }

    /// Who the last comment or suggestion is by.
    fn last_annotation_by(&self) -> String {
        let records = self.read("comments.jsonl");
        let last: Value = serde_json::from_str(records.lines().last().unwrap()).unwrap();
        last["contributor"].as_str().unwrap().to_string()
    }
}

fn succeed(out: Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// The records in the `contributors.jsonl` of `store`, the last of each ID.
fn emails(store: &Path) -> std::collections::BTreeMap<String, String> {
    let text = std::fs::read_to_string(store.join("contributors.jsonl")).unwrap();
    let records = text
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap());
    records
        .map(|r| {
            let get = |key: &str| r[key].as_str().unwrap().to_string();
            (get("id"), get("email"))
        })
        .collect()
}

#[test]
fn everything_written_after_an_email_edit_is_by_the_new_email() {
    let env = Env::new();
    env.edit_email(NEW);
    let person = compute_contributor_id(NEW);
    let agent = compute_agent_contributor_id(NEW, "claude");

    for (args, by) in [(&[][..], &person), (&["--agent", "claude"][..], &agent)] {
        assert_eq!(&env.commit(args), by);
        for command in [
            &["comment", "doc.md", "add", "hi"][..],
            &["suggest", "doc.md", "create", "--line", "1", "uno"],
        ] {
            env.ok(&[args, command].concat());
            assert_eq!(&env.last_annotation_by(), by, "{command:?}");
        }
    }

    let log = env.ok(&["log", "doc.md"]);
    let shown = |email| log.matches(&format!("Alice <{email}>")).count();
    assert_eq!((shown(OLD), shown(NEW)), (1, 2), "{log}");
}

/// Merging a bundle packed after the edit doesn't relabel the old revisions.
#[test]
fn a_merged_bundle_keeps_the_old_email() {
    let env = Env::new();
    env.ok(&["pack", "doc.md", "--output", "bob/doc.verso"]);
    env.ok(&["unpack", "bob/doc.verso"]);
    env.edit_email(NEW);
    env.commit(&[]);
    env.ok(&["pack", "doc.md", "--output", "new.verso"]);
    env.ok(&["merge", "bob/doc.md", "--from", "new.verso"]);

    let expected = [OLD, NEW].map(|e| (compute_contributor_id(e), e.to_string()));
    for store in [".verso.doc", "bob/.verso.doc"] {
        assert_eq!(emails(&env.path(store)), expected.clone().into(), "{store}");
    }
}

/// So the next source is used, and saved in its place without the old ID.
#[test]
fn a_blank_email_is_no_author() {
    for blank in ["", " "] {
        let env = Env::new();
        env.edit_email(blank);
        assert_eq!(env.commit(&[]), compute_contributor_id(OLD));
        let config = env.read("config.toml");
        assert!(config.contains(&format!("email = {OLD:?}\n")), "{config}");
        assert!(!config.contains("contributor_id"), "{config}");

        // Without another source, nothing is written.
        let env = Env::new();
        env.edit_email(blank);
        let (config, contributors) = (env.read("config.toml"), env.read("contributors.jsonl"));
        std::fs::write(env.path("doc.md"), "two\n").unwrap();
        let mut commit = env.verso(&["commit", "doc.md", "-m", "x"]);
        let out = commit.env("VERSO_AUTHOR_EMAIL", blank).output().unwrap();
        assert!(!out.status.success());
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(err.contains("author identity not configured"), "{err}");
        assert_eq!(env.read("config.toml"), config);
        assert_eq!(env.read("contributors.jsonl"), contributors);
    }
}

/// Replacing the store keeps all that is in its `[author]`, also if it names
/// nobody, except for the saved ID.
#[test]
fn a_replaced_store_keeps_an_author_with_a_blank_email() {
    let env = Env::new();
    env.ok(&["pack", "doc.md", "--output", "doc.verso"]);
    env.edit_email("");
    let config = env.read("config.toml");
    let config = config.replace("[author]\n", "[author]\nx-pronouns = \"they\"\n");
    std::fs::write(env.path(".verso.doc/config.toml"), config).unwrap();
    env.ok(&["unpack", "--force", "doc.verso"]);
    let config = env.read("config.toml");
    assert!(config.contains("x-pronouns = \"they\"\n"), "{config}");
    assert!(config.contains("email = \"\"\n"), "{config}");
    assert!(!config.contains("contributor_id"), "{config}");
}

/// Whitespace around an email doesn't make another contributor.
#[test]
fn a_stray_space_is_not_another_email() {
    let env = Env::new();
    env.edit_email(&format!(" {OLD} "));
    assert_eq!(env.commit(&[]), compute_contributor_id(OLD));
    let mut new = env.verso(&["new", "bob/other.md"]);
    let new = new.env("VERSO_AUTHOR_EMAIL", format!("{OLD} "));
    succeed(new.output().unwrap());
    let ids = [".verso.doc", "bob/.verso.other"].map(|s| emails(&env.path(s)));
    let expected = [(compute_contributor_id(OLD), OLD.to_string())].into();
    assert_eq!(ids, [&expected, &expected].map(Clone::clone));
}
