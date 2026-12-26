//! Commands that change a document's `config.toml` keep its comments and the
//! settings verso doesn't know (spec Appendix E).

use std::path::PathBuf;
use std::process::{Command, Stdio};

struct Env {
    tmp: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let env = Env {
            tmp: tempfile::tempdir().unwrap(),
        };
        env.run(&["new", "doc.md"]);
        env
    }

    fn verso(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_verso"));
        cmd.args(args)
            .current_dir(self.tmp.path())
            .env("HOME", self.tmp.path())
            .env("VERSO_HOME", self.tmp.path().join("home"))
            .env("VERSO_AUTHOR_NAME", "Ann")
            .env("VERSO_AUTHOR_EMAIL", "ann@example.com")
            .env_remove("VERSO_AGENT")
            .env_remove("VERSO_SERVER")
            .stdout(Stdio::null());
        cmd
    }

    fn run(&self, args: &[&str]) {
        assert!(self.verso(args).status().unwrap().success(), "{args:?}");
    }

    fn config_path(&self) -> PathBuf {
        self.tmp.path().join(".verso.doc/config.toml")
    }

    fn config(&self) -> String {
        std::fs::read_to_string(self.config_path()).unwrap()
    }
}

const CONFIG: &str = r#"# Settings of the docs team
spec_version = "1.0"

[author] # who
name = "Ann"
email = "ann@example.com"
x-pronouns = "they"

[defaults]
message_required = false # we don't

[sync]
x-every = 5

[remotes]
# The team's server
team = { url = "https://team.example", doc_id = "abc", x-region = "eu" } # main
old = { url = "https://old.example" }

# Ours
[x-team]
owner = "docs"
# The end
"#;

#[test]
fn commands_keep_comments_and_unknown_settings() {
    let env = Env::new();
    std::fs::write(env.config_path(), CONFIG).unwrap();
    let doc = env.tmp.path().join("doc.md");

    std::fs::write(&doc, "one\n").unwrap();
    env.run(&["commit", "doc.md", "-m", "one"]);
    let id = env.config();
    let id = id.lines().find(|l| l.starts_with("contributor_id"));
    let author_end = "x-pronouns = \"they\"\n";
    let with_id = format!("{author_end}{}\n", id.expect("no contributor_id"));
    let mut expected = CONFIG.replace(author_end, &with_id);
    assert_eq!(env.config(), expected);

    env.run(&["remote", "doc.md", "add", "new", "https://new.example"]);
    let old = "old = { url = \"https://old.example\" }\n";
    let new = "new = { url = \"https://new.example\" }\n";
    expected = expected.replace(old, &format!("{old}{new}"));
    assert_eq!(env.config(), expected);

    env.run(&["remote", "doc.md", "remove", "old"]);
    expected = expected.replace(old, "");
    assert_eq!(env.config(), expected);

    env.run(&["daemon", "exclude", "doc.md"]);
    let every = "x-every = 5\n";
    let excluded = expected.replace(every, &format!("{every}excluded = true\n"));
    assert_eq!(env.config(), excluded);
    env.run(&["daemon", "include", "doc.md"]);
    let included = excluded.replace("excluded = true", "excluded = false");
    assert_eq!(env.config(), included);
}

#[test]
fn the_first_commit_without_an_author_keeps_the_rest() {
    let env = Env::new();
    let text = "spec_version = \"1.0\"\n\n# Ours\n[x-team]\nowner = \"docs\"\n";
    std::fs::write(env.config_path(), text).unwrap();
    std::fs::write(env.tmp.path().join("doc.md"), "one\n").unwrap();
    env.run(&["commit", "doc.md", "-m", "one"]);
    let config = env.config();
    assert!(config.starts_with(text), "{config}");
    assert!(config.contains("\n[author]\nname = \"Ann\"\n"), "{config}");
}

#[test]
fn changes_made_at_once_are_all_kept() {
    let env = Env::new();
    std::fs::write(env.config_path(), "spec_version = \"1.0\"\n# kept\n").unwrap();
    std::fs::write(env.tmp.path().join("doc.md"), "one\n").unwrap();
    let names: Vec<String> = (0..8).map(|i| format!("r{i}")).collect();
    let mut commands: Vec<_> = names
        .iter()
        .map(|name| env.verso(&["remote", "doc.md", "add", name, "https://a.example"]))
        .collect();
    commands.push(env.verso(&["commit", "doc.md", "-m", "one"]));
    commands.push(env.verso(&["daemon", "exclude", "doc.md"]));
    let children: Vec<_> = commands.iter_mut().map(|c| c.spawn().unwrap()).collect();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    let config = env.config();
    for name in &names {
        assert!(config.contains(&format!("{name} = {{")), "{config}");
    }
    for kept in ["excluded = true", "[author]", "# kept"] {
        assert!(config.contains(kept), "{config}");
    }
}

#[test]
fn migrating_an_old_store_keeps_the_rest() {
    let env = Env::new();
    let legacy = env.tmp.path().join(".verso");
    std::fs::rename(env.tmp.path().join(".verso.doc"), &legacy).unwrap();
    let text = "# Ours\nspec_version = \"1.0\"\n\n[document]\nfilename = \"doc.md\"\n\
                # Media\nassets_dir = \"media\"\n\n# Team\n[x-team]\nowner = \"docs\"\n";
    std::fs::write(legacy.join("config.toml"), text).unwrap();
    std::fs::create_dir(legacy.join("remotes")).unwrap();
    let remote = "url = \"https://a.example\"\n";
    std::fs::write(legacy.join("remotes/origin.toml"), remote).unwrap();
    env.run(&["migrate", "doc.md"]);
    let expected = text
        .replace("filename = \"doc.md\"\n", "")
        .replace("assets_dir = \"media\"", "assets_dirs = [\"media\"]")
        + "\n[remotes]\norigin = { url = \"https://a.example\" }\n";
    assert_eq!(env.config(), expected);
}

/// One that can't be migrated is left as it is, for another try.
#[test]
fn a_failed_migration_does_not_move_the_store() {
    let valid = "spec_version = \"1.0\"\n";
    let not_a_table = format!("{valid}remotes = 1\n");
    for (config, remote) in [
        (not_a_table.as_str(), "url = \"a\"\n"),
        // Without its URL, no command could read the new config.
        (valid, "doc_id = \"x\"\n"),
    ] {
        let env = Env::new();
        let legacy = env.tmp.path().join(".verso");
        std::fs::rename(env.tmp.path().join(".verso.doc"), &legacy).unwrap();
        std::fs::write(legacy.join("config.toml"), config).unwrap();
        std::fs::create_dir(legacy.join("remotes")).unwrap();
        std::fs::write(legacy.join("remotes/a.toml"), remote).unwrap();
        let out = env.verso(&["migrate", "doc.md"]).output().unwrap();
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(".verso/ was left as it is"), "{err}");
        let after = std::fs::read_to_string(legacy.join("config.toml")).unwrap();
        assert_eq!(after, config);
        assert!(!env.config_path().exists());

        std::fs::write(legacy.join("config.toml"), valid).unwrap();
        std::fs::write(legacy.join("remotes/a.toml"), "url = \"a\"\n").unwrap();
        env.run(&["migrate", "doc.md"]);
        env.run(&["status", "doc.md"]);
    }
}

/// Checking an up-to-date store needs no lock, so it can be read-only.
#[test]
fn migrating_an_up_to_date_store_writes_nothing() {
    let env = Env::new();
    let lock = env.tmp.path().join(".verso.doc/lock");
    std::fs::remove_file(&lock).unwrap();
    let config = env.config();
    env.run(&["migrate", "doc.md"]);
    assert_eq!(env.config(), config);
    assert!(!lock.exists());
}
