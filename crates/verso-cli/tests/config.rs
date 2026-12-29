//! `verso config`: `list` shows each setting with its source and what it
//! overrides, `set author` changes who the document's next changes are by, and
//! `authors` does that for all documents that `[[author_rules]]` are for.

use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const CONFIG: &str = ".verso.plan/config.toml";
const USER_CONFIG: &str = "~/.verso/config.toml";

/// `docs/plan.md`, without a saved author, and `empty`, without documents. In
/// neither does anyone have an identity.
struct Env {
    tmp: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let env = Env {
            tmp: tempfile::tempdir().unwrap(),
        };
        for dir in ["home/.verso", "docs", "empty"] {
            std::fs::create_dir_all(env.path(dir)).unwrap();
        }
        std::fs::write(env.path("docs/plan.md"), "one\n").unwrap();
        let mut new = env.verso("docs", &["new", "plan.md"]);
        new.env("VERSO_AUTHOR_NAME", "Setup")
            .env("VERSO_AUTHOR_EMAIL", "setup@example.com");
        ok(&mut new);
        env.set_config("spec_version = \"1.0\"\n");
        env
    }

    fn path(&self, path: &str) -> PathBuf {
        self.tmp.path().join(path)
    }

    fn verso(&self, dir: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_verso"));
        for (name, _) in std::env::vars_os() {
            let text = name.to_string_lossy();
            if text.starts_with("GIT_") || text.starts_with("VERSO_") {
                cmd.env_remove(name);
            }
        }
        cmd.args(args)
            .current_dir(self.path(dir))
            .stdin(Stdio::null())
            .env("HOME", self.path("home"))
            .env_remove("XDG_CONFIG_HOME")
            .env("VERSO_DAEMON_PORT", "0")
            .env("GIT_CONFIG_GLOBAL", self.path("home/.gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CEILING_DIRECTORIES", self.tmp.path());
        cmd
    }

    fn set_config(&self, text: &str) {
        std::fs::write(self.path("docs").join(CONFIG), text).unwrap();
    }

    fn config(&self) -> String {
        std::fs::read_to_string(self.path("docs").join(CONFIG)).unwrap()
    }

    fn set_user_config(&self, text: &str) {
        std::fs::write(self.path("home/.verso/config.toml"), text).unwrap();
    }

    fn set_git_author(&self) {
        let text = "[user]\n\tname = Git\n\temail = git@example.com\n";
        std::fs::write(self.path("home/.gitconfig"), text).unwrap();
    }

    /// The settings that `list --json` gives in `dir`.
    fn list(&self, dir: &str) -> Listed {
        listed(&mut self.verso(dir, &["config", "list", "--json"]))
    }

    /// Every file in `docs` and the home directory, with its contents.
    fn files(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let mut dirs = vec![self.path("docs"), self.path("home")];
        let mut files = Vec::new();
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    let content = std::fs::read(&path).unwrap();
                    files.push((path, content));
                }
            }
        }
        files.sort();
        files
    }

    /// Change the text and commit it. Returns what that prints.
    fn commit(&self) -> String {
        let path = self.path("docs/plan.md");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, text + "\nmore\n").unwrap();
        ok(&mut self.verso("docs", &["commit", "-m", "edit"])).0
    }
}

fn ok(cmd: &mut Command) -> (String, String) {
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{cmd:?}: {out:?}");
    output(&out)
}

fn fails(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap();
    assert!(!out.status.success(), "{cmd:?}: {out:?}");
    output(&out).1
}

fn output(out: &Output) -> (String, String) {
    let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).unwrap();
    (text(&out.stdout), text(&out.stderr))
}

struct Listed(Value);

fn listed(cmd: &mut Command) -> Listed {
    Listed(serde_json::from_str(&ok(cmd).0).unwrap())
}

impl Listed {
    fn keys(&self) -> Vec<&str> {
        let settings = self.0["settings"].as_array().unwrap();
        settings
            .iter()
            .map(|s| s["key"].as_str().unwrap())
            .collect()
    }

    fn find(&self, key: &str) -> &Value {
        let settings = self.0["settings"].as_array().unwrap();
        let found: Vec<_> = settings.iter().filter(|s| s["key"] == key).collect();
        assert_eq!(found.len(), 1, "{key}: {}", self.0);
        found[0]
    }

    /// Check the values of `key`, from the one in effect to the one used last,
    /// each with its source and the source's name.
    #[track_caller]
    fn check(&self, key: &str, expected: &[(Value, &str, &str)]) {
        let setting = self.find(key);
        let overrides = setting["overrides"].as_array().unwrap();
        let given: Vec<_> = std::iter::once(setting)
            .chain(overrides)
            .map(|g| {
                let text = |key: &str| g[key].as_str().unwrap();
                (g["value"].clone(), text("source"), text("source_name"))
            })
            .collect();
        assert_eq!(given, expected, "{key}");
    }
}

#[test]
fn an_author_is_listed_with_its_source_and_what_it_overrides() {
    let env = Env::new();
    env.set_config(
        "spec_version = \"1.0\"\n[author]\nname = \"Doc\"\nemail = \"doc@example.com\"\n",
    );
    let rule =
        "[[author_rules]]\npath = \"~/../docs/\"\nname = \"Rule\"\nemail = \"rule@example.com\"\n";
    let user = "[author]\nname = \"User\"\nemail = \"user@example.com\"\n";
    env.set_user_config(&format!("{user}{rule}"));
    env.set_git_author();
    let from_rule = format!("author_rules \"~/../docs/\" in {USER_CONFIG}");
    let sources = [
        ("Doc", "document", CONFIG, CONFIG),
        (
            "Env",
            "environment",
            "VERSO_AUTHOR_NAME",
            "VERSO_AUTHOR_EMAIL",
        ),
        ("Rule", "author_rule", &from_rule, &from_rule),
        ("User", "user_config", USER_CONFIG, USER_CONFIG),
        ("Git", "git", "git config", "git config"),
    ];
    // Without the first source, then without the first two, and so on.
    for skipped in 0..=sources.len() {
        match skipped {
            1 => env.set_config("spec_version = \"1.0\"\n"),
            3 => env.set_user_config(user),
            4 => env.set_user_config(""),
            5 => std::fs::remove_file(env.path("home/.gitconfig")).unwrap(),
            _ => {}
        }
        let mut cmd = env.verso("docs", &["config", "list", "--json"]);
        if skipped < 2 {
            cmd.env("VERSO_AUTHOR_NAME", "Env")
                .env("VERSO_AUTHOR_EMAIL", " env@example.com ");
        }
        let (stdout, stderr) = ok(&mut cmd);
        let listed = Listed(serde_json::from_str(&stdout).unwrap());
        let sources = &sources[skipped..];
        if sources.is_empty() {
            assert!(!listed.keys().iter().any(|key| key.starts_with("author")));
            assert!(stderr.contains("no author is configured"), "{stderr}");
            continue;
        }
        assert_eq!(stderr, "");
        let names: Vec<_> = sources
            .iter()
            .map(|(name, source, from, _)| (json!(name), *source, *from))
            .collect();
        listed.check("author.name", &names);
        let email = |name: &str| json!(format!("{}@example.com", name.to_lowercase()));
        let emails: Vec<_> = sources
            .iter()
            .map(|(name, source, _, from)| (email(name), *source, *from))
            .collect();
        listed.check("author.email", &emails);
    }
}

/// As when verso looks for an author.
#[test]
fn half_an_author_isnt_listed() {
    let env = Env::new();
    env.set_config("spec_version = \"1.0\"\n[author]\nname = \"Doc\"\nemail = \" \"\n");
    env.set_user_config("[author]\nemail = \"user@example.com\"\n");
    env.set_git_author();
    let mut cmd = env.verso("docs", &["config", "list", "--json"]);
    cmd.env("VERSO_AUTHOR_EMAIL", "env@example.com");
    let listed = listed(&mut cmd);
    listed.check("author.name", &[(json!("Git"), "git", "git config")]);
}

#[test]
fn settings_that_arent_set_have_their_defaults() {
    let env = Env::new();
    let home = env.path("home/verso");
    let listed = env.list("docs");
    let document = std::path::Path::new(listed.0["document"].as_str().unwrap());
    assert!(document.is_absolute() && document.ends_with("docs/plan.md"));
    let mut with_file = env.verso("docs", &["config", "plan.md", "list", "--json"]);
    assert_eq!(self::listed(&mut with_file).0, listed.0);
    let expected = [
        ("document.assets_dirs", json!(["assets"])),
        ("merge.auto_resolve", json!(true)),
        ("sync.auto_push", json!(true)),
        ("sync.excluded", json!(false)),
        ("default_server", json!("https://vso.pub")),
        ("defaults.home", json!(home.to_str().unwrap())),
        ("daemon.max_active_sync", json!(50)),
        ("daemon.pinned", json!([])),
    ];
    assert_eq!(listed.keys(), expected.clone().map(|(key, _)| key));
    for (key, value) in expected {
        listed.check(key, &[(value, "default", "default")]);
    }
}

#[test]
fn a_documents_settings_are_listed() {
    let env = Env::new();
    env.set_config(
        "spec_version = \"1.0\"\n[document]\nassets_dirs = [\"img\", \"media\"]\n\
         [defaults]\nmessage_required = false\n[merge]\nauto_resolve = false\n\
         [sync]\nauto_push = false\nexcluded = true\n[remotes]\n\
         origin = { url = \"https://me:secret@example.com\", doc_id = \"abc\", auto_push = true }\n\
         backup = { url = \"https://backup.example\" }\n",
    );
    let listed = env.list("docs");
    let in_file = |value: Value| (value, "document", CONFIG);
    let general = format!("sync.auto_push in {CONFIG}");
    listed.check("document.assets_dirs", &[in_file(json!(["img", "media"]))]);
    listed.check("merge.auto_resolve", &[in_file(json!(false))]);
    listed.check("sync.auto_push", &[in_file(json!(false))]);
    listed.check("sync.excluded", &[in_file(json!(true))]);
    listed.check(
        "remotes.origin.url",
        &[in_file(json!("https://example.com"))],
    );
    listed.check("remotes.origin.doc_id", &[in_file(json!("abc"))]);
    listed.check(
        "remotes.origin.auto_push",
        &[in_file(json!(true)), (json!(false), "document", &general)],
    );
    listed.check(
        "remotes.backup.auto_push",
        &[(json!(false), "document", &general)],
    );
    let has = |part: &str| listed.keys().iter().any(|key| key.contains(part));
    assert!(!has("message_required") && !has("backup.doc_id"));

    // The old name of a setting, and a remote without any `auto_push`.
    env.set_config(
        "spec_version = \"1.0\"\n[document]\nassets_dir = \"img\"\n[remotes]\n\
         origin = { url = \"https://example.com\" }\n",
    );
    let listed = env.list("docs");
    let old_name = format!("document.assets_dir in {CONFIG}");
    listed.check(
        "document.assets_dirs",
        &[(json!(["img"]), "document", &old_name)],
    );
    listed.check(
        "remotes.origin.auto_push",
        &[(json!(true), "default", "default")],
    );
}

/// As an older verso left it.
#[test]
fn an_exclusion_only_in_the_index_is_listed() {
    let env = Env::new();
    ok(&mut env.verso("docs", &["daemon", "exclude"]));
    env.set_config("spec_version = \"1.0\"\n");
    let index = "~/.verso/state.db";
    env.list("docs")
        .check("sync.excluded", &[(json!(true), "index", index)]);
    env.set_config("spec_version = \"1.0\"\n[sync]\nexcluded = false\n");
    env.list("docs")
        .check("sync.excluded", &[(json!(false), "document", CONFIG)]);
}

#[test]
fn outside_a_document_the_users_settings_are_listed() {
    let env = Env::new();
    env.set_user_config(
        "default_server = \"local\"\n[servers]\nlocal = \"http://localhost:3894\"\n\
         [author]\nname = \"User\"\nemail = \"user@example.com\"\n[defaults]\nhome = \"/docs\"\n\
         [daemon]\nmax_active_sync = 5\npinned = [\"~/a.md\"]\n",
    );
    let mut cmd = env.verso("empty", &["config", "list", "--json"]);
    let listed_in = |cmd: &mut Command| listed(cmd);
    let listed = listed_in(cmd.env("VERSO_SERVER", "https://env.example"));
    assert_eq!(listed.0["document"], Value::Null);
    let in_file = |value: Value| (value, "user_config", USER_CONFIG);
    for (key, value) in [
        ("author.name", json!("User")),
        ("author.email", json!("user@example.com")),
        ("servers.local", json!("http://localhost:3894")),
        ("defaults.home", json!("/docs")),
        ("daemon.max_active_sync", json!(5)),
        ("daemon.pinned", json!(["~/a.md"])),
    ] {
        listed.check(key, &[in_file(value)]);
    }
    let env_server = (json!("https://env.example"), "environment", "VERSO_SERVER");
    listed.check("default_server", &[env_server, in_file(json!("local"))]);
    assert_eq!(listed.keys().len(), 7, "{:?}", listed.keys());

    // A blank one doesn't count.
    let listed = listed_in(cmd.env("VERSO_SERVER", " "));
    listed.check("default_server", &[in_file(json!("local"))]);
}

/// Although that is the default too.
#[test]
fn an_empty_list_of_pinned_documents_is_the_users() {
    let env = Env::new();
    env.set_user_config("[daemon]\npinned = []\n");
    env.list("empty")
        .check("daemon.pinned", &[(json!([]), "user_config", USER_CONFIG)]);
}

/// They are shown with the name of the person.
#[test]
fn past_revisions_by_an_agent_show_a_new_name_too() {
    let env = Env::new();
    let set = |author: &str| ok(&mut env.verso("docs", &["config", "set", "author", author])).0;
    let commit = |text: &str| {
        std::fs::write(env.path("docs/plan.md"), text).unwrap();
        let args = ["--agent", "claude", "commit", "-m", "edit"];
        ok(&mut env.verso("docs", &args));
    };
    set("Alice <alice@example.com>");
    commit("two\n");
    let stdout = set("Alice Author <Alice@example.com>");
    assert!(stdout.contains("will show the new name"), "{stdout}");
    commit("three\n");
    let log = ok(&mut env.verso("docs", &["log"])).0;
    let shown = "claude for Alice Author <Alice@example.com>";
    assert_eq!(log.matches(shown).count(), 2, "{log}");
}

#[test]
fn text_output_is_in_columns() {
    let env = Env::new();
    env.set_config(
        "spec_version = \"1.0\"\n[author]\nname = \"Al\\u001b[31m\"\nemail = \"alice@work.example\"\n",
    );
    env.set_user_config("[author]\nname = \"Alice\"\nemail = \"alice@personal.example\"\n");
    let (stdout, stderr) = ok(&mut env.verso("docs", &["config", "plan.md", "list"]));
    assert_eq!(stderr, "");
    let lines: Vec<_> = stdout.lines().collect();
    assert!(lines[0].contains("Al\u{fffd}[31m"), "{stdout}");
    let column = lines[2].find(CONFIG).unwrap();
    assert!(lines[2].starts_with("author.email "), "{stdout}");
    assert!(lines[2].contains("  alice@work.example  "), "{stdout}");
    assert!(lines[3].trim_start().starts_with("alice@personal.example"));
    assert_eq!(&lines[3][column..], format!("{USER_CONFIG} (overridden)"));
    let line = lines
        .iter()
        .find(|l| l.starts_with("sync.auto_push "))
        .unwrap();
    assert_eq!(&line[column..], "default");
}

#[test]
fn urls_are_listed_without_secrets() {
    let env = Env::new();
    env.set_config(
        "spec_version = \"1.0\"\n[remotes]\n\
         origin = { url = \"https://me:pw@h.example/x?token=s#t\" }\n",
    );
    env.set_user_config("[servers]\na = \"https://h.example#t\"\n");
    let mut cmd = env.verso("docs", &["config", "list", "--json"]);
    let listed = listed(cmd.env("VERSO_SERVER", "https://h.example/?token=s"));
    let value = |key: &str| listed.find(key)["value"].clone();
    assert_eq!(value("remotes.origin.url"), "https://h.example/x?…");
    assert_eq!(value("servers.a"), "https://h.example#…");
    assert_eq!(value("default_server"), "https://h.example/?…");
}

#[test]
fn names_in_keys_are_quoted_as_in_toml() {
    let env = Env::new();
    env.set_config(
        "spec_version = \"1.0\"\n[remotes.\"a.b\"]\nurl = \"https://ab.example\"\n\
         [remotes.c-d]\nurl = \"https://cd.example\"\n",
    );
    env.set_user_config("[servers]\n\"x y\" = \"https://xy.example\"\n");
    let listed = env.list("docs");
    for (key, url) in [
        ("remotes.\"a.b\".url", "https://ab.example"),
        ("remotes.c-d.url", "https://cd.example"),
        ("servers.\"x y\"", "https://xy.example"),
    ] {
        assert_eq!(listed.find(key)["value"], url);
    }
}

#[test]
fn if_nothing_can_be_listed_only_the_reason_is_shown() {
    let env = Env::new();
    env.set_config(
        "spec_version = \"1.0\"\n[document]\nassets_dir = \"a\"\nassets_dirs = [\"b\"]\n",
    );
    let err = fails(&mut env.verso("docs", &["config", "list"]));
    assert!(err.contains("both assets_dir and assets_dirs"), "{err}");
    assert!(!err.contains("no author"), "{err}");
}

#[test]
fn list_writes_nothing() {
    let env = Env::new();
    env.set_git_author();
    let before = env.files();
    ok(&mut env.verso("docs", &["config", "list"]));
    ok(&mut env.verso("empty", &["config", "list"]));
    assert!(env.files() == before);
}

#[test]
fn with_several_documents_the_file_is_needed() {
    let env = Env::new();
    std::fs::write(env.path("docs/other.md"), "one\n").unwrap();
    let mut new = env.verso("docs", &["new", "other.md"]);
    new.env("VERSO_AUTHOR_NAME", "Setup")
        .env("VERSO_AUTHOR_EMAIL", "setup@example.com");
    ok(&mut new);
    let err = fails(&mut env.verso("docs", &["config", "list"]));
    assert!(err.contains("verso config plan.md list"), "{err}");
    let author = "Alice <alice@example.com>";
    let err = fails(&mut env.verso("docs", &["config", "set", "author", author]));
    let command = "verso config plan.md set author \"<name> <<email>>\"";
    assert!(err.contains(command), "{err}");
}

#[test]
fn set_author_changes_only_the_author() {
    let env = Env::new();
    env.set_config(
        "# Mine\nspec_version = \"1.0\"\nfuture = 1\n\n# Who\n[author]\nname = \"Old\" # me\n\
         email = \"old@example.com\"\nx = 2\n\n[x-vendor]\na = 1 # one\n",
    );
    let expected = env
        .config()
        .replace("Old", "Alice Author")
        .replace("old@example.com", "alice@work.example");
    let author = " Alice Author  <alice@work.example> ";
    let (stdout, stderr) = ok(&mut env.verso("docs", &["config", "set", "author", author]));
    assert_eq!(env.config(), expected);
    assert_eq!(stderr, "");
    let first = "The next changes to plan.md will be by Alice Author <alice@work.example>\n";
    assert!(stdout.starts_with(first), "{stdout}");
    assert!(
        stdout.ends_with("\nPast revisions keep their author\n"),
        "{stdout}"
    );
    let quiet = ["--quiet", "config", "plan.md", "set", "author", author];
    assert_eq!(ok(&mut env.verso("docs", &quiet)), Default::default());
}

#[test]
fn set_author_needs_a_name_and_an_email() {
    let env = Env::new();
    let before = env.config();
    for author in [
        "Alice",
        "alice@example.com",
        "<a@example.com>",
        "Alice <>",
        "Alice < >",
        "",
        // What hints have in place of a name and an email.
        "Name <email>",
        "Alice <alice>",
        "Alice <@example.com>",
        "Alice <alice@>",
        "Alice <a b@example.com>",
        "A\nB <alice@example.com>",
        "Alice <alice@exam\u{7}ple.com>",
        "Alice\u{202e} <alice@example.com>",
    ] {
        let err = fails(&mut env.verso("docs", &["config", "set", "author", author]));
        assert!(err.contains("invalid author"), "{author}: {err}");
        assert_eq!(env.config(), before);
    }
}

/// Nothing else can read such a config.
#[test]
fn set_author_repairs_half_an_author() {
    let env = Env::new();
    env.set_config("spec_version = \"1.0\"\n[author]\nemail = \"alice@example.com\"\n");
    let err = fails(&mut env.verso("docs", &["config", "list"]));
    assert!(err.contains("needs a name and an email"), "{err}");
    assert!(
        err.contains("use `verso config plan.md set author 'Name <email>'`"),
        "{err}"
    );
    let author = "Alice <alice@example.com>";
    ok(&mut env.verso("docs", &["config", "set", "author", author]));
    let stdout = env.commit();
    assert!(stdout.ends_with(&format!("(as {author})\n")), "{stdout}");
}

#[test]
fn past_revisions_keep_their_author() {
    let env = Env::new();
    let set = |author: &str| ok(&mut env.verso("docs", &["config", "set", "author", author])).0;
    set("Alice <alice@example.com>");
    env.commit();
    set("Alice <alice@work.example>");
    let stdout = env.commit();
    assert!(
        stdout.ends_with("(as Alice <alice@work.example>)\n"),
        "{stdout}"
    );
    let log = ok(&mut env.verso("docs", &["log"])).0;
    let newest = log.find("alice@work.example").unwrap();
    assert!(newest < log.find("alice@example.com").unwrap(), "{log}");

    // The names of contributors are looked up by email.
    let stdout = set("Alice Author <alice@example.com>");
    assert!(stdout.contains("will show the new name"), "{stdout}");
    env.commit();
    let log = ok(&mut env.verso("docs", &["log"])).0;
    assert_eq!(
        log.matches("Alice Author <alice@example.com>").count(),
        2,
        "{log}"
    );
}

const WORK_RULE: &str = "[author]\nname = \"Alice\"\nemail = \"alice@personal.example\"\n\
     [[author_rules]]\npath = \"~/work/\"\nemail = \"alice@work.example\"\n";

#[test]
fn new_documents_in_a_folder_with_a_rule_get_its_author() {
    let env = Env::new();
    env.set_user_config(WORK_RULE);
    for (dir, email) in [
        ("home/work", "alice@work.example"),
        ("home/work/client", "alice@work.example"),
        ("home/workshop", "alice@personal.example"),
    ] {
        std::fs::create_dir_all(env.path(dir)).unwrap();
        // What `list` says without a document is what a new one gets.
        assert_eq!(env.list(dir).find("author.email")["value"], email, "{dir}");
        std::fs::write(env.path(dir).join("a.md"), "one\n").unwrap();
        // The document's folder counts, not the current one.
        let file = format!("../{dir}/a.md");
        assert_eq!(ok(&mut env.verso("docs", &["new", &file])).1, "");
        let config = env.path(dir).join(".verso.a/config.toml");
        let config: toml::Table =
            toml::from_str(&std::fs::read_to_string(config).unwrap()).unwrap();
        assert_eq!(config["author"]["name"].as_str(), Some("Alice"));
        assert_eq!(config["author"]["email"].as_str(), Some(email), "{dir}");
    }
}

#[test]
fn a_bad_rule_gives_a_warning_and_other_settings_still_work() {
    let env = Env::new();
    let bad = "[[author_rules]]\npath = \"work\"\nemail = 5\n";
    env.set_user_config(&format!(
        "default_server = \"https://a.example\"\n{WORK_RULE}{bad}"
    ));
    let warning = format!(
        "warning: ignoring rule 2 (\"work\") of author_rules in {USER_CONFIG}: \
         its path is not absolute and doesn't start with ~/\n"
    );
    let (stdout, stderr) = ok(&mut env.verso("docs", &["config", "list", "--json"]));
    assert_eq!(stderr, warning);
    let listed = Listed(serde_json::from_str(&stdout).unwrap());
    assert_eq!(listed.find("default_server")["value"], "https://a.example");
    let email = &listed.find("author.email")["value"];
    assert_eq!(email, "alice@personal.example");

    // Once, though a commit looks for the author several times.
    std::fs::write(env.path("docs/plan.md"), "two\n").unwrap();
    let (stdout, stderr) = ok(&mut env.verso("docs", &["commit", "-m", "edit"]));
    assert_eq!(stderr, warning);
    assert!(
        stdout.contains("(as Alice <alice@personal.example>)"),
        "{stdout}"
    );
}

#[test]
fn without_a_home_directory_the_warning_about_a_rule_says_so() {
    let env = Env::new();
    env.set_user_config(WORK_RULE);
    let mut cmd = env.verso("docs", &["config", "list"]);
    cmd.env("VERSO_HOME", env.path("home/.verso"))
        .env_remove("HOME")
        .env_remove("USERPROFILE");
    let (_, stderr) = ok(&mut cmd);
    assert!(stderr.contains("there is no home directory"), "{stderr}");
}

/// What `config authors` prints after the path for a document in `~/work` that has the personal email.
const TO_WORK: &str = "alice@personal.example -> alice@work.example";

/// [`Env`] with [`WORK_RULE`], and with documents that were made with the personal
/// email before there was a rule.
fn env_with_old_documents(files: &[&str]) -> Env {
    let env = Env::new();
    for file in files {
        let path = env.path(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "one\n").unwrap();
        let mut new = env.verso("docs", &["new", path.to_str().unwrap()]);
        new.env("VERSO_AUTHOR_NAME", "Alice")
            .env("VERSO_AUTHOR_EMAIL", "alice@personal.example");
        ok(&mut new);
    }
    env.set_user_config(WORK_RULE);
    env
}

/// The path of the config of the document at `file`.
fn config_of(env: &Env, file: &str) -> PathBuf {
    let file = env.path(file);
    let stem = file.file_stem().unwrap().to_str().unwrap();
    file.with_file_name(format!(".verso.{stem}/config.toml"))
}

/// The email saved for the document at `file`.
fn saved_email(env: &Env, file: &str) -> String {
    let config = std::fs::read_to_string(config_of(env, file)).unwrap();
    let config: toml::Table = toml::from_str(&config).unwrap();
    config["author"]["email"].as_str().unwrap().to_string()
}

#[test]
fn documents_in_a_folder_are_switched_to_the_author_of_its_rule() {
    let files = [
        "home/work/plan.md",
        "home/work/q1/budget.md",
        "home/other.md",
    ];
    let env = env_with_old_documents(&files);
    let config = config_of(&env, files[0]);
    let text = std::fs::read_to_string(&config).unwrap();
    let text = format!("# Mine\nfuture = 1\n{text}\n[x-vendor]\na = 1 # one\n");
    std::fs::write(&config, &text).unwrap();
    // `docs/plan.md` has no rule, and neither has `other.md`.
    let expected = format!("plan.md         {TO_WORK}\nq1/budget.md    {TO_WORK}\n");

    let before = env.files();
    for args in [
        &["config", "authors"][..],
        &["config", "authors", "--under", "."],
    ] {
        let (stdout, stderr) = ok(&mut env.verso("home/work", args));
        assert_eq!(stdout, expected);
        assert!(stderr.contains("Nothing was changed"), "{stderr}");
    }
    assert!(env.files() == before);

    // A shell can leave the `~` to verso.
    let args = ["config", "authors", "--under=~/work/q1", "--yes"];
    let (stdout, _) = ok(&mut env.verso("empty", &args));
    let line = format!("~/work/q1/budget.md    {TO_WORK}\n");
    assert_eq!(stdout, line + "Switched 1 document\n");
    assert_eq!(saved_email(&env, files[0]), "alice@personal.example");

    let revisions = |file: &str| {
        let objects = config_of(&env, file).with_file_name("objects");
        std::fs::read_dir(objects).unwrap().count()
    };
    let count = revisions(files[0]);
    let (stdout, _) = ok(&mut env.verso("home/work", &["config", "authors", "--yes"]));
    assert_eq!(
        stdout,
        format!("plan.md    {TO_WORK}\nSwitched 1 document\n")
    );
    let expected = text.replace("alice@personal.example", "alice@work.example");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), expected);
    assert_eq!(revisions(files[0]), count);
    assert_eq!(saved_email(&env, files[2]), "alice@personal.example");

    std::fs::write(env.path(files[0]), "two\n").unwrap();
    let (stdout, _) = ok(&mut env.verso("home/work", &["commit", "-m", "edit"]));
    assert!(
        stdout.contains("(as Alice <alice@work.example>)"),
        "{stdout}"
    );
    let store = verso_core::store::Store::open_for_file(&env.path(files[0])).unwrap();
    let head = store.read_revision(&store.read_head().unwrap().unwrap());
    let head = head.unwrap();
    let id = verso_core::objects::compute_contributor_id;
    assert_eq!(head.contributor, id("alice@work.example"));
    let first = store.read_revision(&head.parents[0]).unwrap();
    assert_eq!(first.contributor, id("alice@personal.example"));

    let (stdout, stderr) = ok(&mut env.verso("docs", &["config", "authors", "--yes"]));
    assert_eq!(stdout, "");
    assert!(stderr.starts_with("note: no document"), "{stderr}");
}

#[test]
fn only_the_documents_named_are_switched() {
    let files = ["home/work/a.md", "home/work/b.md", "home/work/c.md"];
    let env = env_with_old_documents(&files);
    // One before the action counts too, and each only once.
    let args = ["config", "a.md", "authors", "../work/b.md", "a.md", "--yes"];
    let (stdout, _) = ok(&mut env.verso("home/work", &args));
    let listed = format!("a.md    {TO_WORK}\nb.md    {TO_WORK}\n");
    assert_eq!(stdout, listed + "Switched 2 documents\n");
    assert_eq!(saved_email(&env, files[2]), "alice@personal.example");

    let args = ["config", "authors", "a.md", "../../docs/plan.md", "--yes"];
    let (stdout, stderr) = ok(&mut env.verso("home/work", &args));
    assert_eq!(stdout, "");
    assert!(stderr.contains("a.md already has"), "{stderr}");
    assert!(stderr.contains("plan.md isn't in the path"), "{stderr}");

    let args = ["config", "authors", "missing.md", "c.md", "--yes"];
    let stderr = fails(&mut env.verso("home/work", &args));
    assert!(stderr.contains("skipped missing.md: no store"), "{stderr}");
    assert_eq!(saved_email(&env, files[2]), "alice@work.example");

    for args in [
        ["config", "authors", "c.md", "--under", "."],
        ["config", "c.md", "authors", "--under", "."],
    ] {
        let out = env.verso("home/work", &args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
    }
    let args = ["config", "authors", "--under", "missing"];
    let stderr = fails(&mut env.verso("home/work", &args));
    assert!(stderr.contains("not a folder: missing"), "{stderr}");
}

#[test]
fn documents_that_cant_be_switched_dont_stop_the_others() {
    let files = [
        "home/work/a-gone.md",
        "home/work/b-broken.md",
        "home/work/c-half.md",
        "home/work/d-locked.md",
        "home/work/e.md",
    ];
    let env = env_with_old_documents(&files);
    std::fs::remove_file(env.path(files[0])).unwrap();
    std::fs::write(config_of(&env, files[1]), "url = \"https://me:secret@").unwrap();
    std::fs::write(config_of(&env, files[2]), "[author]\nname = \"A\"\n").unwrap();
    let locked = verso_core::store::Store::open_for_file(&env.path(files[3])).unwrap();
    let guard = locked.lock().unwrap();

    let mut cmd = env.verso("home/work", &["config", "authors", "--yes"]);
    let out = cmd.env("VERSO_LOCK_TIMEOUT", "1").output().unwrap();
    drop(guard);
    let (stdout, stderr) = output(&out);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let listed = format!("d-locked.md    {TO_WORK}\ne.md           {TO_WORK}\n");
    assert_eq!(stdout, listed + "Switched 1 document\n");
    for problem in [
        "skipped a-gone.md: file not found",
        "skipped b-broken.md: failed to parse config.toml\n",
        "skipped c-half.md: [author] in .verso.c-half/config.toml needs a name and an email",
        "skipped d-locked.md: timed out",
        "could not switch 1 document",
    ] {
        assert!(stderr.contains(problem), "{problem}: {stderr}");
    }
    assert_eq!(saved_email(&env, files[3]), "alice@personal.example");
    assert_eq!(saved_email(&env, files[4]), "alice@work.example");

    // Those that were never listed aren't failures, as they can stay for good.
    ok(&mut env.verso("home/work", &["config", "authors", "d-locked.md", "--yes"]));
    ok(&mut env.verso("home/work", &["config", "authors", "--yes"]));
}

#[test]
fn names_are_listed_if_they_differ() {
    let files = ["home/work/a.md", "home/work/b.md", "home/work/c.md"];
    let env = env_with_old_documents(&files);
    for (file, author) in [
        ("a.md", "Al <alice@work.example>"),
        ("b.md", "Bob <bob@example.com>"),
        // The same contributor.
        ("c.md", "Alice <Alice@Work.example>"),
    ] {
        ok(&mut env.verso("home/work", &["config", file, "set", "author", author]));
    }
    let (stdout, stderr) = ok(&mut env.verso("home/work", &["config", "authors"]));
    let new = "Alice <alice@work.example>";
    assert_eq!(
        stdout,
        format!(
            "a.md    Al <alice@work.example> -> {new}\nb.md    Bob <bob@example.com> -> {new}\n"
        )
    );
    assert!(stderr.contains("will show the new name"), "{stderr}");
}

#[test]
fn a_rule_without_a_usable_author_switches_nothing() {
    let env = env_with_old_documents(&["home/work/a.md"]);
    let authors = ["config", "authors", "--yes"];
    env.set_user_config("");
    let (stdout, stderr) = ok(&mut env.verso("home/work", &authors));
    assert_eq!(stdout, "");
    assert!(stderr.contains("no usable [[author_rules]]"), "{stderr}");
    let named = ["config", "authors", "a.md", "--yes"];
    fails(&mut env.verso("home/work", &named));

    env.set_user_config(&WORK_RULE.replace("alice@work.example", "alice"));
    let (stdout, stderr) = ok(&mut env.verso("home/work", &authors));
    assert_eq!(stdout, "");
    assert!(stderr.contains("not an email address"), "{stderr}");
    assert!(!stderr.contains("note:"), "{stderr}");
    assert_eq!(
        saved_email(&env, "home/work/a.md"),
        "alice@personal.example"
    );
}

#[test]
fn a_document_is_listed_once_however_its_path_is_written() {
    let env = env_with_old_documents(&["home/work/a.md"]);
    let mut args = vec!["config", "authors", "a.md", "../work/a.md", "--yes"];
    // On a disk that ignores case.
    if env.path("home/work/A.md").exists() {
        args.push("A.md");
    }
    let (stdout, _) = ok(&mut env.verso("home/work", &args));
    assert!(stdout.ends_with("\nSwitched 1 document\n"), "{stdout}");
    assert_eq!(stdout.lines().count(), 2, "{stdout}");
}

#[cfg(unix)]
#[test]
fn a_symlink_to_a_folder_is_for_the_documents_in_it() {
    let env = env_with_old_documents(&["home/work/a.md"]);
    std::os::unix::fs::symlink(env.path("home/work"), env.path("empty/link")).unwrap();
    let args = ["config", "authors", "--under", "link"];
    let (stdout, _) = ok(&mut env.verso("empty", &args));
    assert_eq!(stdout, format!("~/work/a.md    {TO_WORK}\n"));
}

/// As with `| head`.
#[test]
fn a_closed_stdout_is_no_failure() {
    let env = env_with_old_documents(&["home/work/a.md"]);
    let mut cmd = env.verso("home/work", &["config", "authors", "--yes"]);
    let mut child = cmd.stdout(Stdio::piped()).spawn().unwrap();
    drop(child.stdout.take());
    assert!(child.wait().unwrap().success());
    assert_eq!(saved_email(&env, "home/work/a.md"), "alice@work.example");
}

/// With the invalid bytes replaced, its path is that of another document.
#[cfg(unix)]
#[test]
fn a_path_with_invalid_unicode_isnt_mistaken_for_another() {
    use std::os::unix::ffi::OsStrExt;
    let other = "home/work/x\u{fffd}/plan.md";
    let env = env_with_old_documents(&[other, "home/work/a.md"]);
    let folder = std::ffi::OsStr::from_bytes(b"x\xff");
    let work = env.path("home/work");
    // Not all file systems allow such a name. Without the folder, the path is still
    // not the other document's.
    let copied = Command::new("cp")
        .arg("-R")
        .args([work.join("x\u{fffd}"), work.join(folder)])
        .output();
    let is_there = copied.unwrap().status.success();
    assert!(is_there || cfg!(target_os = "macos"));

    let mut cmd = env.verso("home/work", &["config", "authors", "--yes", "a.md"]);
    let stderr = fails(cmd.arg(std::path::Path::new(folder).join("plan.md")));
    assert!(stderr.contains("isn't valid Unicode"), "{stderr}");
    assert_eq!(saved_email(&env, other), "alice@personal.example");
    assert_eq!(saved_email(&env, "home/work/a.md"), "alice@work.example");

    if is_there {
        // A folder in the index that became a symlink to it.
        std::fs::rename(work.join("x\u{fffd}"), work.join("y")).unwrap();
        std::os::unix::fs::symlink(folder, work.join("x\u{fffd}")).unwrap();
        let (_, stderr) = ok(&mut env.verso("home/work", &["config", "authors", "--yes"]));
        assert!(stderr.contains("isn't valid Unicode"), "{stderr}");
        let copy = std::fs::read_to_string(work.join(folder).join(CONFIG)).unwrap();
        assert!(copy.contains("alice@personal.example"), "{copy}");
    }
}
