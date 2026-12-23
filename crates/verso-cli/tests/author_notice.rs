//! Integration tests for the stderr notice printed when the author identity
//! is taken from git config and saved to a document's config.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const NOTICE_PREFIX: &str = "note: using identity \"Git User <git@example.com>\" from git config";

struct Env {
    tmp: tempfile::TempDir,
    home: PathBuf,
    work: PathBuf,
}

impl Env {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(
            home.join(".gitconfig"),
            "[user]\n\tname = Git User\n\temail = git@example.com\n",
        )
        .unwrap();
        Env { tmp, home, work }
    }

    /// Run `verso` in the work dir with git identity available only via the
    /// temp gitconfig and no VERSO_AUTHOR_* env vars. Requires `git` on PATH.
    fn verso(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_verso"));
        cmd.args(args)
            .current_dir(&self.work)
            .env("HOME", &self.home)
            .env_remove("VERSO_HOME")
            .env("GIT_CONFIG_GLOBAL", self.home.join(".gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            // Keep git from finding an enclosing repo's local config.
            .env("GIT_CEILING_DIRECTORIES", self.tmp.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_CONFIG")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("VERSO_AUTHOR_NAME")
            .env_remove("VERSO_AGENT")
            .env_remove("VERSO_AUTHOR_EMAIL")
            .env_remove("GIT_AUTHOR_NAME")
            .env_remove("GIT_AUTHOR_EMAIL");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        let out = self.verso(args).output().unwrap();
        assert!(
            out.status.success(),
            "verso {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn run_with_env_author(&self, args: &[&str]) -> Output {
        let out = self
            .verso(args)
            .env("VERSO_AUTHOR_NAME", "Env User")
            .env("VERSO_AUTHOR_EMAIL", "env@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "verso {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn config_path(&self) -> PathBuf {
        self.work.join(".verso.doc").join("config.toml")
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).unwrap()
}

fn notice_count(out: &Output) -> usize {
    stderr(out).matches(NOTICE_PREFIX).count()
}

/// Remove the `[author]` table from a document's config.toml.
fn strip_author(config: &Path) {
    let text = std::fs::read_to_string(config).unwrap();
    let mut value: toml::Table = toml::from_str(&text).unwrap();
    value.remove("author");
    std::fs::write(config, toml::to_string(&value).unwrap()).unwrap();
}

#[test]
fn git_fallback_prints_notice_once_on_new() {
    let env = Env::new();
    let out = env.run(&["new", "doc.md"]);
    assert_eq!(notice_count(&out), 1, "stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("doc.md;"), "stderr: {err}");
    assert!(
        err.contains(
            "set [author] in .verso.doc/config.toml or VERSO_AUTHOR_NAME/VERSO_AUTHOR_EMAIL to override"
        ),
        "stderr: {err}"
    );
    assert!(!stdout(&out).contains("note:"));

    // Identity is now saved; later commands stay silent.
    std::fs::write(env.work.join("doc.md"), "hello\n").unwrap();
    let out = env.run(&["commit", "doc.md", "-m", "edit"]);
    assert_eq!(notice_count(&out), 0, "stderr: {}", stderr(&out));
}

#[test]
fn git_fallback_notice_printed_with_quiet() {
    let env = Env::new();
    let out = env.run(&["new", "doc.md", "--quiet"]);
    assert_eq!(notice_count(&out), 1, "stderr: {}", stderr(&out));
    // --quiet keeps stdout empty; the notice goes to stderr only.
    assert_eq!(stdout(&out), "");
}

/// A comment whose target isn't found saves nothing, so the notice is left for
/// the first command that does save the identity.
#[test]
fn git_fallback_notice_waits_for_a_command_that_saves_the_identity() {
    let env = Env::new();
    env.run_with_env_author(&["new", "doc.md"]);
    strip_author(&env.config_path());
    let args = ["comment", "doc.md", "add", "hi", "--line", "99"];
    let out = env.verso(&args).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(notice_count(&out), 0, "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("out of range"), "{}", stderr(&out));
    let out = env.run(&["comment", "doc.md", "add", "hi"]);
    assert_eq!(notice_count(&out), 1, "stderr: {}", stderr(&out));
}

#[test]
fn env_vars_print_no_notice() {
    let env = Env::new();
    let out = env.run_with_env_author(&["new", "doc.md"]);
    assert_eq!(notice_count(&out), 0, "stderr: {}", stderr(&out));
    assert!(!stderr(&out).contains("note: using identity"));
}

#[test]
fn config_author_prints_no_notice() {
    let env = Env::new();
    env.run_with_env_author(&["new", "doc.md"]);
    // [author] is now in config; a plain run (git identity available) must
    // use it without a notice.
    std::fs::write(env.work.join("doc.md"), "hello\n").unwrap();
    let out = env.run(&["commit", "doc.md", "-m", "edit"]);
    assert!(!stderr(&out).contains("note: using identity"));
    let config = std::fs::read_to_string(env.config_path()).unwrap();
    assert!(config.contains("env@example.com"), "config: {config}");
    assert!(!config.contains("git@example.com"), "config: {config}");
}

#[test]
fn comment_add_without_saved_author_prints_notice() {
    let env = Env::new();
    env.run_with_env_author(&["new", "doc.md"]);
    strip_author(&env.config_path());

    let out = env.run(&["comment", "add", "a comment", "--quiet"]);
    assert_eq!(notice_count(&out), 1, "stderr: {}", stderr(&out));

    // Saved now; the next comment is silent.
    let out = env.run(&["comment", "add", "another"]);
    assert_eq!(notice_count(&out), 0, "stderr: {}", stderr(&out));
}

#[test]
fn comment_add_with_author_override_prints_no_notice() {
    let env = Env::new();
    env.run_with_env_author(&["new", "doc.md"]);
    strip_author(&env.config_path());

    let out = env.run(&[
        "comment",
        "add",
        "a comment",
        "--author",
        "Override <override@example.com>",
    ]);
    assert!(
        !stderr(&out).contains("note: using identity"),
        "stderr: {}",
        stderr(&out)
    );
}

/// Write the user config (`$HOME/.verso/config.toml`) under the temp home.
fn write_user_config(env: &Env, toml: &str) {
    let dir = env.home.join(".verso");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), toml).unwrap();
}

#[test]
fn user_config_author_beats_git_and_prints_no_notice() {
    let env = Env::new();
    write_user_config(
        &env,
        "[author]\nname = \"User Config\"\nemail = \"user@example.com\"\n",
    );
    let out = env.run(&["new", "doc.md"]);
    assert_eq!(notice_count(&out), 0, "stderr: {}", stderr(&out));
    let config = std::fs::read_to_string(env.config_path()).unwrap();
    assert!(config.contains("user@example.com"), "{config}");
    assert!(!config.contains("git@example.com"), "{config}");
}

#[test]
fn env_vars_beat_user_config_author() {
    let env = Env::new();
    write_user_config(
        &env,
        "[author]\nname = \"User Config\"\nemail = \"user@example.com\"\n",
    );
    env.run_with_env_author(&["new", "doc.md"]);
    let config = std::fs::read_to_string(env.config_path()).unwrap();
    assert!(config.contains("env@example.com"), "{config}");
    assert!(!config.contains("user@example.com"), "{config}");
}

#[test]
fn partial_user_config_author_falls_back_to_git() {
    let env = Env::new();
    write_user_config(&env, "[author]\nname = \"Only Name\"\n");
    let out = env.run(&["new", "doc.md"]);
    assert_eq!(notice_count(&out), 1, "stderr: {}", stderr(&out));
}

/// A failed `verso new` (no author identity) must not leave a half-initialized
/// `.verso.<stem>/` behind, so a retry succeeds.
#[test]
fn new_without_identity_rolls_back_and_retry_succeeds() {
    let env = Env::new();
    std::fs::write(env.home.join(".gitconfig"), "").unwrap();
    std::fs::write(env.work.join("draft.md"), "# Draft\n").unwrap();

    let out = env.verso(&["new", "draft.md"]).output().unwrap();
    assert!(!out.status.success());
    assert!(!env.work.join(".verso.draft").exists());
    assert_eq!(
        std::fs::read_to_string(env.work.join("draft.md")).unwrap(),
        "# Draft\n"
    );

    env.run_with_env_author(&["new", "draft.md"]);
    assert!(env.work.join(".verso.draft/HEAD").exists());

    // A new (non-existent) file is also removed on failure.
    let out = env.verso(&["new", "fresh.md"]).output().unwrap();
    assert!(!out.status.success());
    assert!(!env.work.join(".verso.fresh").exists());
    assert!(!env.work.join("fresh.md").exists());
}

/// `verso new` on an existing store fails without deleting it.
#[test]
fn new_on_existing_store_keeps_it() {
    let env = Env::new();
    std::fs::write(env.work.join("doc.md"), "# Doc\n").unwrap();
    env.run(&["new", "doc.md"]);
    let out = env.verso(&["new", "doc.md"]).output().unwrap();
    assert!(!out.status.success());
    assert!(env.work.join(".verso.doc/HEAD").exists());
}
