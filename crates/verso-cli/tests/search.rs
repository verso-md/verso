//! End-to-end tests of `verso search` (CLI reference §4).

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const NO_DOCUMENTS: &str =
    "No indexed verso documents. Open or commit a document first, or pass --dir <path>.";

/// A state directory and a directory of documents, `work`.
struct Env {
    tmp: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let env = Env {
            tmp: tempfile::tempdir().unwrap(),
        };
        fs::create_dir(env.file("")).unwrap();
        env
    }

    fn file(&self, name: &str) -> PathBuf {
        self.tmp.path().join("work").join(name)
    }

    fn home(&self) -> PathBuf {
        self.tmp.path().join("state")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_verso"));
        command
            .args(args)
            .current_dir(self.file(""))
            .env("VERSO_HOME", self.home())
            .env("HOME", self.tmp.path())
            .env("VERSO_AUTHOR_NAME", "Alice")
            .env("VERSO_AUTHOR_EMAIL", "alice@example.com")
            .env_remove("VERSO_AGENT");
        command
    }

    fn output(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Run a command that must succeed. Returns stdout and stderr.
    fn run(&self, args: &[&str]) -> (String, String) {
        let out = self.output(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (text(out.stdout), text(out.stderr))
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.file(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// Create a document that is in the document index.
    fn add(&self, name: &str, text: &str) {
        self.write(name, text);
        self.run(&["new", self.file(name).to_str().unwrap()]);
    }

    /// Create a document as if it had been cloned: only on disk.
    fn add_unindexed(&self, name: &str, text: &str) {
        self.write(name, text);
        let other_home = self.tmp.path().join("other-state");
        let mut new = self.command(&["new", self.file(name).to_str().unwrap()]);
        let out = new.env("VERSO_HOME", other_home).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    fn json(&self, args: &[&str]) -> Vec<Value> {
        let (stdout, _) = self.run(&[&["search", "--json"], args].concat());
        serde_json::from_str(&stdout).unwrap()
    }

    fn state_db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.home().join("state.db")).unwrap()
    }

    fn local_id(&self, slug: &str) -> String {
        let sql = "SELECT local_id FROM documents WHERE slug = ?1";
        let id = self.state_db().query_row(sql, [slug], |row| row.get(0));
        id.unwrap()
    }

    fn set_remote(&self, name: &str, url: &str, doc_id: &str) {
        self.run(&["remote", name, "add", "origin", url, "--doc-id", doc_id]);
    }

    fn archive(&self, slug: &str) {
        let sql = "UPDATE documents SET archived = 1 WHERE slug = ?1";
        assert_eq!(self.state_db().execute(sql, [slug]).unwrap(), 1);
    }

    /// The slugs of the documents found, best first.
    fn slugs(&self, args: &[&str]) -> Vec<String> {
        let results = self.json(args).into_iter();
        results
            .map(|r| r["slug"].as_str().unwrap().to_string())
            .collect()
    }

    /// A line of `verso search --status`.
    fn status(&self, label: &str) -> String {
        let (stdout, _) = self.run(&["search", "--status"]);
        let line = stdout.lines().find_map(|l| l.strip_prefix(label));
        line.unwrap_or_else(|| panic!("no {label} in {stdout}"))
            .trim()
            .to_string()
    }

    /// Hold the lock of a running update.
    fn lock(&self) -> fs::File {
        fs::create_dir_all(self.home().join("search")).unwrap();
        let mut options = fs::OpenOptions::new();
        let path = self.home().join("search/search.lock");
        let file = options.create(true).append(true).open(path).unwrap();
        file.try_lock().unwrap();
        file
    }
}

#[test]
fn a_typo_finds_the_word_and_its_line() {
    let env = Env::new();
    env.add(
        "local.md",
        "# Local *setup*\n\nintro\n\n## Run it\n\nSee [the\ndocs](x.md) and **more**.\n\n```\nstart the daemon\n```\n",
    );
    env.add("other.md", "# Other\n\nthe rest\n");
    let (stdout, stderr) = env.run(&["search", "daemn"]);
    assert_eq!(
        stdout,
        "1. Local setup (local.md)\n   Run it  (line 11)\n   See the docs and more. start the daemon\n"
    );
    assert_eq!(stderr, "");

    // Not only when it is the only word.
    assert_eq!(env.slugs(&["the daemn"]), ["local", "other"]);
    assert_eq!(env.slugs(&["the daemn", "--fuzzy", "0"]).len(), 2);
    let (stdout, stderr) = env.run(&["search", "daemn", "--fuzzy", "0"]);
    assert_eq!((stdout.as_str(), stderr.as_str()), ("", "No matches.\n"));
    assert_eq!(env.slugs(&["dmn", "--fuzzy", "2"]), [""; 0], "too short");
    assert_eq!(env.slugs(&["deamn", "--fuzzy", "2"]), ["local"]);
}

#[test]
fn no_match_is_a_success() {
    let env = Env::new();
    env.add("a.md", "# A\n\ntext\n");
    let (stdout, stderr) = env.run(&["search", "zzyzxqq"]);
    assert_eq!((stdout.as_str(), stderr.as_str()), ("", "No matches.\n"));
    let (stdout, _) = env.run(&["search", "zzyzxqq", "--json"]);
    assert_eq!(stdout, "[]\n");
    let (_, stderr) = env.run(&["--quiet", "search", "zzyzxqq"]);
    assert_eq!(stderr, "");
}

#[test]
fn json_has_the_documented_fields() {
    let env = Env::new();
    env.add(
        "a.md",
        "# Alpha\n\nzebra zebra zebra\n\n## B\n\nzebra zebra\n\n## C > d\n\nzebra\n\n## E\n\nzebra and other words\n",
    );
    let url = ["http://localhost:1", "--doc-id", "doc123"];
    env.run(&[&["remote", "a.md", "add", "origin"][..], &url].concat());
    let results = env.json(&["zebra"]);
    assert_eq!(results.len(), 1);
    let result = results[0].as_object().unwrap();
    let mut keys: Vec<_> = result.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "doc_id",
            "local_id",
            "match_kind",
            "path",
            "score",
            "sections",
            "slug",
            "title"
        ]
    );
    let path = fs::canonicalize(env.file("a.md")).unwrap();
    assert_eq!(result["path"], path.to_str().unwrap());
    assert_eq!(result["slug"], "a");
    assert_eq!(result["title"], "Alpha");
    assert_eq!(result["match_kind"], "lexical");
    assert_eq!(result["doc_id"], "doc123");
    assert_eq!(result["local_id"], env.local_id("a"));
    assert!(result["score"].as_f64().unwrap() > 0.0);
    // The best section and at most two more.
    let sections = result["sections"].as_array().unwrap();
    assert_eq!(sections.len(), 3);
    let c = sections.iter().find(|s| s["heading"] == "C > d").unwrap();
    assert_eq!(
        *c,
        serde_json::json!({
            "heading": "C > d", "heading_slug": "c--d",
            "line_start": 9, "line_end": 11, "snippet": "zebra",
        })
    );
}

#[test]
fn title_and_path_matches_show_the_start_of_the_document() {
    let env = Env::new();
    env.add("notes/roadmap.md", "# Quarterly goals\n\nFirst words.\n");
    for query in ["quarterly", "roadmap", "notes"] {
        let (stdout, _) = env.run(&["search", query]);
        assert_eq!(
            stdout, "1. Quarterly goals (notes/roadmap.md)\n   (line 1)\n   First words.\n",
            "{query}"
        );
    }
}

#[test]
fn ranking_phrases_and_short_words() {
    let env = Env::new();
    env.add("text.md", "# One\n\n## Part\n\ntokens for an api\n");
    env.add("heading.md", "# Two\n\n## Tokens\n\nwords here\n");
    env.add("title.md", "# Tokens\n\n## Part\n\nwords there\n");
    let expected = ["title", "heading", "text"];
    assert_eq!(env.slugs(&["tokens"]), expected);
    assert_eq!(env.slugs(&["tokens", "--limit", "2"]), expected[..2]);
    assert_eq!(env.slugs(&["\"words here\""]), ["heading"]);
    assert_eq!(env.slugs(&["\"here words\""]), [""; 0]);
    assert_eq!(env.slugs(&["api"]), ["text"]);
    assert_eq!(env.slugs(&["apu"]), [""; 0]);
    // An exact match in the text, and a typo in a title.
    assert_eq!(env.slugs(&["api tokans", "--limit", "1"]), ["text"]);
    assert_eq!(env.slugs(&["there quarterley api"])[..], ["title", "text"]);
}

#[test]
fn edits_are_found_without_a_commit_and_deleted_documents_are_not() {
    let env = Env::new();
    env.add("a.md", "# A\n\nfirst words\n");
    env.add("b.md", "# B\n\nfirst words\n");
    assert_eq!(env.slugs(&["first"]).len(), 2);
    env.write("a.md", "# A\n\nsecond version\n");
    assert_eq!(env.status("Stale documents:"), "1");
    assert_eq!(env.slugs(&["first"]), ["b"]);
    assert_eq!(env.slugs(&["second"]), ["a"]);

    // The store alone isn't a document.
    fs::remove_file(env.file("b.md")).unwrap();
    assert_eq!(env.slugs(&["first"]), [""; 0]);
    assert_eq!(env.status("Documents:"), "1");

    // Also when no documents are left.
    fs::remove_file(env.file("a.md")).unwrap();
    let (stdout, stderr) = env.run(&["search", "second"]);
    assert_eq!((stdout.as_str(), stderr.trim()), ("", NO_DOCUMENTS));
    assert_eq!(env.status("Documents:"), "0");
}

#[test]
fn a_new_modification_time_alone_does_not_index_again() {
    let env = Env::new();
    env.add("a.md", "# A\n\ntext\n");
    env.run(&["search", "text"]);
    let data = fs::read_dir(env.home().join("search"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    let commit = || fs::read(data.join("lexical/meta.json")).unwrap();
    let before = commit();
    let options = fs::OpenOptions::new().write(true).open(env.file("a.md"));
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    options.unwrap().set_modified(later).unwrap();
    assert_eq!(env.status("Stale documents:"), "0");
    assert_eq!(env.slugs(&["text"]), ["a"]);
    assert_eq!(commit(), before);
    env.run(&["search", "--reindex"]);
    assert_ne!(commit(), before);
}

#[test]
fn dir_searches_only_there_and_stays_out_of_other_searches() {
    let env = Env::new();
    env.add("used.md", "# Used\n\nshared words\n");
    env.add_unindexed("clone/found.md", "# Found\n\nshared words\n");
    env.add_unindexed("clone/deep/er.md", "# Deeper\n\nshared words\n");
    env.add_unindexed("clone/node_modules/x.md", "# X\n\nshared words\n");
    env.add_unindexed("clone/target/y.md", "# Y\n\nshared words\n");
    env.add_unindexed("clone/.git/z.md", "# Z\n\nshared words\n");
    env.add_unindexed("clone/gone.md", "# Gone\n\nshared words\n");
    env.write("clone/plain.md", "# Not a verso document\n\nshared words\n");
    fs::remove_file(env.file("clone/gone.md")).unwrap();

    assert_eq!(env.slugs(&["shared"]), ["used"]);
    for dir in ["clone", "clone/deep/../../clone"] {
        let mut found = env.slugs(&["shared", "--dir", dir]);
        found.sort();
        assert_eq!(found, ["er", "found"], "{dir}");
    }
    // Neither search removed the other's documents, or shows them.
    assert_eq!(env.status("Documents:"), "3");
    assert_eq!(env.slugs(&["shared"]), ["used"]);
    let (recent, _) = env.run(&["recent"]);
    assert_eq!(recent.lines().count(), 1);

    fs::create_dir(env.file("empty")).unwrap();
    let (stdout, stderr) = env.run(&["search", "shared", "--dir", "empty"]);
    assert_eq!(stdout, "");
    assert_eq!(stderr, "No verso documents under empty.\n");
    for not_a_directory in ["missing", "used.md"] {
        let out = env.output(&["search", "shared", "--dir", not_a_directory]);
        assert_eq!(out.status.code(), Some(1), "{not_a_directory}");
    }
}

#[cfg(unix)]
#[test]
fn spellings_of_a_path_are_one_document_and_symlinks_keep_their_name() {
    use std::os::unix::fs::symlink;
    let env = Env::new();
    env.add("real/source.md", "# S\n\nshared words\n");
    symlink("source.md", env.file("real/demo.md")).unwrap();
    env.run(&["new", env.file("real/demo.md").to_str().unwrap()]);
    symlink("real", env.file("alias")).unwrap();
    for dir in ["real", "alias", "real/../alias", "."] {
        let results = env.json(&["shared", "--dir", dir]);
        let mut paths: Vec<_> = results.iter().map(|r| r["path"].as_str()).collect();
        paths.sort();
        let real = fs::canonicalize(env.file("real")).unwrap();
        let expected = [real.join("demo.md"), real.join("source.md")];
        assert_eq!(paths, expected.each_ref().map(|p| p.to_str()), "{dir}");
    }
    assert_eq!(env.slugs(&["shared"]).len(), 2);
    assert_eq!(env.status("Documents:"), "2");
}

#[cfg(unix)]
#[test]
fn dir_follows_symlinks_once_and_not_out_of_the_directory() {
    use std::os::unix::fs::symlink;
    let env = Env::new();
    env.add_unindexed("outside.md", "# O\n\nshared words\n");
    env.add_unindexed("elsewhere/linked.md", "# L\n\nshared words\n");
    env.add_unindexed("ws/d0/inside.md", "# I\n\nshared words\n");
    symlink("..", env.file("ws/up")).unwrap();
    symlink("../elsewhere", env.file("ws/other")).unwrap();
    // Taking every path through these would never end.
    for from in 0..12 {
        fs::create_dir_all(env.file(&format!("ws/d{from}"))).unwrap();
        for to in 0..12 {
            let link = env.file(&format!("ws/d{from}/to{to}"));
            symlink(format!("../d{to}"), link).unwrap();
        }
    }
    let mut found = env.slugs(&["shared", "--dir", "ws"]);
    found.sort();
    assert_eq!(found, ["inside", "linked"]);
}

#[cfg(unix)]
#[test]
fn dir_does_not_enter_skipped_directories_through_symlinks() {
    use std::os::unix::fs::symlink;
    let env = Env::new();
    let text = "# T\n\nshared words\n";
    // Only names below the searched directory count, not `target` above it.
    env.add_unindexed("target/ws/kept.md", text);
    env.add_unindexed("target/ws/target/a.md", text);
    env.add_unindexed("target/ws/node_modules/pkg/b.md", text);
    env.add_unindexed("target/ws/.hidden/c.md", text);
    env.add_unindexed("elsewhere/node_modules/d.md", text);
    for (to, link) in [
        ("target", "build"),
        ("node_modules/pkg", "vendored"),
        (".hidden", "shown"),
        ("../../elsewhere/node_modules", "modules"),
    ] {
        symlink(to, env.file("target/ws").join(link)).unwrap();
    }
    assert_eq!(env.slugs(&["shared", "--dir", "target/ws"]), ["kept"]);
}

#[cfg(unix)]
#[test]
fn directories_that_cannot_be_read_are_reported() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    env.add_unindexed("ws/a.md", "# A\n\nwords\n");
    env.add_unindexed("ws/locked/b.md", "# B\n\nwords\n");
    let set_mode = |mode| {
        let permissions = fs::Permissions::from_mode(mode);
        fs::set_permissions(env.file("ws/locked"), permissions).unwrap();
    };
    // The second can be listed, but not entered.
    for mode in [0o000, 0o400] {
        set_mode(mode);
        let part = env.output(&["search", "words", "--dir", "ws"]);
        let all = env.output(&["search", "words", "--dir", "ws/locked"]);
        set_mode(0o700);
        assert!(part.status.success(), "{part:?}");
        assert!(part.stdout.starts_with(b"1. A (ws/a.md)"), "{part:?}");
        assert!(part.stderr.starts_with(b"warning: could not read "));
        assert_eq!(all.status.code(), Some(1), "{all:?}");
    }
}

#[cfg(unix)]
#[test]
fn indexed_documents_in_a_directory_that_cannot_be_read_now_are_still_found() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    let text = "# T\n\nshared words\n";
    env.add_unindexed("ws/open.md", text);
    env.add_unindexed("ws/locked/a.md", text);
    env.add_unindexed("ws/locked/deep/b.md", text);
    // Indexed too, but not for a search of `ws`.
    env.add_unindexed("ws/locked/target/c.md", text);
    env.add_unindexed("elsewhere/d.md", text);
    for dir in ["ws", "ws/locked/target", "elsewhere"] {
        assert!(!env.slugs(&["shared", "--dir", dir]).is_empty());
    }
    let set_mode = |mode| {
        let permissions = fs::Permissions::from_mode(mode);
        fs::set_permissions(env.file("ws/locked"), permissions).unwrap();
    };
    for mode in [0o000, 0o400] {
        set_mode(mode);
        let out = env.output(&["search", "shared", "--dir", "ws", "--json"]);
        set_mode(0o700);
        assert!(out.status.success(), "{out:?}");
        let results: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
        let mut found: Vec<_> = results
            .iter()
            .map(|r| r["slug"].as_str().unwrap())
            .collect();
        found.sort_unstable();
        assert_eq!(found, ["a", "b", "open"]);
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(stderr.contains("warning: could not read"), "{stderr}");
    }
}

#[test]
fn archived_documents_are_only_found_with_dir() {
    let env = Env::new();
    env.add("kept.md", "# K\n\nshared words\n");
    env.add("archived.md", "# A\n\nshared words\n");
    env.archive("archived");
    assert_eq!(env.slugs(&["shared"]), ["kept"]);
    assert_eq!(env.slugs(&["shared", "--dir", "."]).len(), 2);
}

#[test]
fn an_update_elsewhere_is_reported() {
    let env = Env::new();
    env.add("a.md", "# A\n\nfirst words\n");
    assert_eq!(env.slugs(&["first"]), ["a"]);
    let lock = env.lock();
    let (_, stderr) = env.run(&["search", "first"]);
    assert_eq!(stderr, "", "nothing changed");
    drop(lock);

    env.write("a.md", "# A\n\nsecond version\n");
    let _lock = env.lock();
    let (stdout, stderr) = env.run(&["search", "first"]);
    assert!(stdout.contains("first words"), "{stdout}");
    assert!(stderr.contains("may be out of date"), "{stderr}");
    let quiet = |args: &[&str]| env.run(&[&["--quiet", "search", "first"], args].concat()).1;
    assert_eq!(quiet(&[]), "");
    assert!(quiet(&["--reindex"]).contains("may be out of date"));
    // Without a query, that would be all it does.
    let out = env.output(&["search", "--reindex"]);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn searches_at_the_same_time_all_find_the_document() {
    let env = Env::new();
    env.add("a.md", "# A\n\nfirst words\n");
    // The first round builds the index.
    for round in 0..2 {
        let searches: Vec<_> = (0..8)
            .map(|_| {
                let mut search = env.command(&["search", "first"]);
                search.stdout(Stdio::piped()).stderr(Stdio::piped());
                search.spawn().unwrap()
            })
            .collect();
        for search in searches {
            let out = search.wait_with_output().unwrap();
            assert!(out.status.success(), "{out:?}");
            assert!(out.stdout.starts_with(b"1. A (a.md)"), "{round}: {out:?}");
            // While one updates the index, others may say so.
            assert!(round == 0 || out.stderr.is_empty(), "{out:?}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_named_pipe_is_skipped() {
    let env = Env::new();
    env.add("a.md", "# A\n\nfirst words\n");
    env.add("pipe.md", "# P\n\nfirst words\n");
    let make_pipe = || {
        fs::remove_file(env.file("pipe.md")).unwrap();
        let made = Command::new("mkfifo").arg(env.file("pipe.md")).status();
        assert!(made.unwrap().success());
    };
    // Killed at the end, so that a search that hangs fails the test.
    let search = |args: &[&str]| {
        let mut search = env.command(&[&["search"], args].concat());
        search.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = search.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                child.kill().unwrap();
                panic!("{args:?} hangs");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        (
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    make_pipe();
    for args in [
        &["first"][..],
        &["first", "--reindex"],
        &["first", "--dir", "."],
    ] {
        let (stdout, stderr) = search(args);
        assert_eq!(stdout, "1. A (a.md)\n   (line 3)\n   first words\n");
        assert!(stderr.starts_with("warning: could not read "), "{stderr}");
        assert!(stderr.ends_with("pipe.md\n"), "{stderr}");
    }
    search(&["--status"]);

    // One that was indexed as a file before.
    fs::remove_file(env.file("pipe.md")).unwrap();
    env.write("pipe.md", "# P\n\nfirst words\n");
    assert_eq!(env.slugs(&["first"]).len(), 2);
    make_pipe();
    for args in [&["first"][..], &["first", "--reindex"]] {
        assert!(search(args).1.contains("could not read"));
    }
}

#[test]
fn an_empty_or_unreadable_document_index_gives_a_hint() {
    let env = Env::new();
    let (stdout, stderr) = env.run(&["search", "words", "--json"]);
    assert_eq!((stdout.as_str(), stderr.trim()), ("[]\n", NO_DOCUMENTS));
    assert!(!env.home().exists(), "nothing is created");

    fs::create_dir(env.home()).unwrap();
    fs::write(env.home().join("state.db"), "not a database ".repeat(100)).unwrap();
    let (stdout, stderr) = env.run(&["search", "words"]);
    assert_eq!(stdout, "");
    assert!(stderr.starts_with("warning: "), "{stderr}");
    assert!(stderr.trim_end().ends_with(NO_DOCUMENTS), "{stderr}");
    // Whether a document is on this machine isn't known then.
    for host in ["https://verso.example", "http://localhost"] {
        let (stdout, stderr) = env.run(&["search", &format!("{host}/d/abc")]);
        assert_eq!(stdout, "");
        assert!(stderr.starts_with("warning: "), "{stderr}");
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
    }
    // It isn't needed to search a directory.
    env.add_unindexed("a.md", "# A\n\nwords\n");
    assert_eq!(env.slugs(&["words", "--dir", "."]), ["a"]);
}

#[test]
fn status_and_reindex_need_no_query() {
    let env = Env::new();
    env.add("a.md", "# A\n\nwords\n\n## B\n\nmore\n");
    assert_eq!(env.status("Documents:"), "0");
    assert_eq!(env.status("Stale documents:"), "1");
    assert_eq!(env.status("Cache size:"), "0 B");
    let (stdout, stderr) = env.run(&["search", "--reindex"]);
    assert_eq!(
        (stdout.as_str(), stderr.trim()),
        ("", "Search index rebuilt.")
    );
    assert_eq!(env.status("Documents:"), "1");
    assert_eq!(env.status("Sections:"), "2");
    assert_eq!(env.status("Stale documents:"), "0");
    assert_eq!(env.status("Embedding provider:"), "none");
    assert_ne!(env.status("Cache size:"), "0 B");
    assert_eq!(env.slugs(&["words", "--reindex"]), ["a"]);
}

#[test]
fn invalid_arguments_exit_2() {
    let env = Env::new();
    env.add("a.md", "# A\n\nwords\n");
    let invalid: [&[&str]; 8] = [
        &[],
        &["words", "--mode", "semantic"],
        &["words", "--mode", "psychic"],
        &["words", "--fuzzy", "3"],
        &["words", "--limit", "0"],
        &["words", "--status"],
        &["--status", "--json"],
        &["--status", "--reindex"],
    ];
    for args in invalid {
        let out = env.output(&[&["search"], args].concat());
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty() && !out.stderr.is_empty(), "{args:?}");
    }
    for mode in ["lexical", "hybrid"] {
        assert_eq!(env.slugs(&["words", "--mode", mode]), ["a"]);
    }
}

#[test]
fn output_that_is_not_to_a_terminal_has_no_color() {
    let env = Env::new();
    env.add("a.md", "# A\n\nwords\n");
    for variable in ["VERSO_NO_COLOR", "NO_COLOR", "UNRELATED"] {
        let mut search = env.command(&["search", "words"]);
        let out = search.env(variable, "1").output().unwrap();
        assert_eq!(out.stdout, b"1. A (a.md)\n   (line 3)\n   words\n");
    }
}

const SERVER: &str = "https://verso.example";

#[test]
fn a_bare_id_puts_its_document_before_text_matches() {
    let env = Env::new();
    env.add("target.md", "# Target\n\nfirst words\n");
    let id = env.local_id("target");
    env.set_remote("target.md", SERVER, "Doc-1_x");
    // The document itself matches as text too, but is listed once.
    env.write("target.md", &format!("# Target\n\nsee {id} and Doc-1_x\n"));
    env.add("mention.md", &format!("# {id}\n\nDoc-1_x\n"));

    let results = env.json(&[&id]);
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["slug"], "target");
    assert_eq!(results[0]["match_kind"], "address");
    assert_eq!(results[0]["score"], Value::Null);
    assert_eq!(results[0]["local_id"], id);
    assert_eq!(results[0]["doc_id"], "Doc-1_x");
    assert_eq!(results[1]["slug"], "mention");
    assert_eq!(results[1]["match_kind"], "lexical");
    assert!(results[1]["score"].as_f64().unwrap() > 0.0);

    assert_eq!(env.slugs(&["Doc-1_x"]), ["target", "mention"]);
    assert_eq!(env.slugs(&["Doc-1_x", "--limit", "1"]), ["target"]);
    // Another case is only text.
    let results = env.json(&["doc-1_X"]);
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|r| r["match_kind"] == "lexical"));

    // No text match is needed.
    env.write("target.md", "# Target\n\nfirst words\n");
    fs::remove_file(env.file("mention.md")).unwrap();
    let (stdout, stderr) = env.run(&["search", &id]);
    assert_eq!(
        stdout,
        "1. Target (target.md)\n   (line 1)\n   first words\n"
    );
    assert_eq!(stderr, "");
}

#[test]
fn a_local_url_finds_only_its_document_on_any_port() {
    let env = Env::new();
    env.add("a.md", "# A\n\nhttp localhost words\n");
    env.add("b.md", "# B\n\nhttp localhost words\n");
    let id = env.local_id("a");
    for host in ["127.0.0.1:3773", "localhost:4000", "[::1]"] {
        let url = format!("http://{host}/d/{id}/any-slug?x=1");
        assert_eq!(env.slugs(&[&url]), ["a"], "{host}");
    }
    assert!(!env.home().join("search").exists(), "not needed");
    // The ID is only this machine's.
    assert_eq!(env.slugs(&[&format!("{SERVER}/d/{id}")]), [""; 0]);

    // A share link of a server on this machine. Its port counts.
    env.set_remote("b.md", "http://localhost:4000", "shared");
    assert_eq!(env.slugs(&["http://localhost:4000/d/shared/b"]), ["b"]);
    assert_eq!(env.slugs(&["http://localhost:4001/d/shared/b"]), [""; 0]);
}

#[test]
fn a_share_link_finds_every_copy_from_its_server() {
    let env = Env::new();
    for name in ["one", "two", "other"] {
        env.add(&format!("{name}.md"), "# T\n\nwords\n");
    }
    env.set_remote("one.md", SERVER, "same");
    env.set_remote("two.md", &format!("{SERVER}/"), "same");
    env.set_remote("other.md", "https://other.example", "same");
    for path in ["same", "same/old-slug", "same/x.md#gone"] {
        let mut found = env.slugs(&[&format!("{SERVER}/d/{path}")]);
        found.sort();
        assert_eq!(found, ["one", "two"], "{path}");
    }
    let url = format!("{SERVER}/d/same");
    assert_eq!(env.slugs(&[&url, "--limit", "1"]).len(), 1);
    assert_eq!(env.slugs(&["https://other.example/d/same"]), ["other"]);
    assert_eq!(env.slugs(&["same"]).len(), 3, "a bare ID has no server");
}

#[test]
fn a_heading_in_the_url_selects_the_section() {
    let env = Env::new();
    let long = "many words here\n\n".repeat(600);
    env.add(
        "a.md",
        &format!("# Title\n\nintro\n\n## Part\n\n### Café time\n\ntext\n\n## Long\n\n{long}"),
    );
    let url = format!("http://localhost/d/{}", env.local_id("a"));
    for fragment in ["café-time", "caf%C3%A9-time", "cafe%CC%81-time"] {
        let (stdout, _) = env.run(&["search", &format!("{url}#{fragment}")]);
        assert_eq!(
            stdout, "1. Title (a.md)\n   Part > Café time  (line 7)\n   text\n",
            "{fragment}"
        );
    }
    let results = env.json(&[&format!("{url}#long")]);
    let section = &results[0]["sections"][0];
    assert_eq!(section["heading_slug"], "long");
    assert_eq!(section["line_start"], 11);
    assert_eq!(section["line_end"], 11 + 2 * 600, "all of a long section");

    for fragment in ["", "#", "#no-such-heading"] {
        let results = env.json(&[&format!("{url}{fragment}")]);
        assert_eq!(results.len(), 1, "{fragment}");
        let sections = results[0]["sections"].as_array().unwrap();
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0]["heading_slug"], Value::Null);
        assert_eq!(sections[0]["line_start"], 1);
        assert_eq!(sections[0]["snippet"], "intro");
    }
}

#[test]
fn a_heading_in_raw_html_can_be_linked_to() {
    let env = Env::new();
    let long = "many words here\n\n".repeat(600);
    env.add(
        "a.md",
        &format!(
            "<h1>Top</h1>\n\nintro\n\n## Part\n\nbefore\n\n<h2 id=\"target\">Target</h2>\n\n\
             its text\n\n<h3>\nNo id\n</h3>\n\nmore\n\n## Next\n\n{long}\
             <h2 id=\"late\">Late</h2>\n\nend\n"
        ),
    );
    let url = format!("http://localhost/d/{}", env.local_id("a"));
    let (stdout, _) = env.run(&["search", &format!("{url}#target")]);
    assert_eq!(
        stdout,
        "1. a (a.md)\n   Part  (line 9)\n   Target its text\n"
    );
    let late = 21 + 2 * 600;
    for (id, heading, lines, snippet) in [
        ("top", "", (1, 3), "Top intro"),
        ("target", "Part", (9, 11), "Target its text"),
        ("no-id", "Part", (13, 17), "No id more"),
        ("late", "Next", (late, late + 2), "Late end"),
    ] {
        let results = env.json(&[&format!("{url}#{id}")]);
        let expected = serde_json::json!([{
            "heading": heading, "heading_slug": id,
            "line_start": lines.0, "line_end": lines.1, "snippet": snippet,
        }]);
        assert_eq!(results[0]["sections"], expected, "{id}");
    }
}

#[test]
fn headings_that_differ_in_normalization_are_told_apart() {
    let env = Env::new();
    env.add("a.md", "# T\n");
    // Committing would make them the same.
    env.write(
        "a.md",
        "# T\n\n## Caf\u{e9}\n\nfirst\n\n## Cafe\u{301}\n\nsecond\n",
    );
    let url = format!("http://localhost/d/{}", env.local_id("a"));
    for (fragment, line, snippet) in [("caf%C3%A9", 3, "first"), ("cafe%CC%81", 7, "second")] {
        let results = env.json(&[&format!("{url}#{fragment}")]);
        let section = &results[0]["sections"][0];
        assert_eq!(section["line_start"], line, "{fragment}");
        assert_eq!(section["line_end"], line + 2, "{fragment}");
        assert_eq!(section["snippet"], snippet, "{fragment}");
    }
}

#[test]
fn a_url_of_no_document_is_not_searched_as_text() {
    let env = Env::new();
    env.add(
        "a.md",
        "# A\n\nhttps verso example localhost d missing plan\n",
    );
    let share_link = format!("{SERVER}/d/missing/plan");
    let (stdout, stderr) = env.run(&["search", &format!("{share_link}?x=1#plan")]);
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        format!("No document on this machine is known to have that link. To get it, run: verso pull '{share_link}'\n")
    );
    let local = "http://localhost:3773/d/missing";
    let (stdout, stderr) = env.run(&["search", local]);
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        format!("No document on this machine is known to have the URL {local}.\n")
    );
    assert_eq!(env.run(&["search", "--json", local]).0, "[]\n");
    assert_eq!(env.run(&["--quiet", "search", local]).1, "");

    // One whose file is gone isn't found either.
    env.set_remote("a.md", SERVER, "missing");
    assert_eq!(env.slugs(&[&share_link]), ["a"]);
    fs::remove_file(env.file("a.md")).unwrap();
    let (stdout, stderr) = env.run(&["search", &share_link]);
    assert_eq!(stdout, "");
    assert!(stderr.contains("verso pull"), "{stderr}");
}

#[test]
fn other_urls_are_searched_as_text() {
    let env = Env::new();
    env.add("a.md", "# A\n\nsee https://verso.example/docs/guide\n");
    let results = env.json(&["https://verso.example/docs/guide"]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["match_kind"], "lexical");
}

#[test]
fn links_to_other_sites_that_look_like_share_links_are_searched_as_text() {
    let env = Env::new();
    let link = "https://docs.google.com/document/d/1AbC_xyz-99/edit";
    env.add("a.md", &format!("# A\n\nsee {link}\n"));
    let results = env.json(&[link]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["match_kind"], "lexical");
    let (_, stderr) = env.run(&["search", link]);
    assert_eq!(stderr, "");

    // A verso server can have a path too, and is known by its documents.
    env.add("b.md", "# B\n\nwords\n");
    env.set_remote("b.md", "https://verso.example/base", "doc1");
    assert_eq!(env.slugs(&["https://verso.example/base/d/doc1/b"]), ["b"]);
    let (stdout, stderr) = env.run(&["search", "https://verso.example/base/d/doc2"]);
    assert_eq!(stdout, "");
    assert!(stderr.contains("verso pull"), "{stderr}");
}

#[test]
fn a_document_found_by_its_id_is_shown_without_a_search_index() {
    let env = Env::new();
    env.add("a.md", "# A\n\nwords\n");
    let id = env.local_id("a");
    // Not a directory, so there can be no index in it.
    fs::write(env.home().join("search"), "").unwrap();
    let (stdout, stderr) = env.run(&["search", &id]);
    assert_eq!(stdout, "1. A (a.md)\n   (line 1)\n   words\n");
    assert!(
        stderr.starts_with("warning: could not search the text"),
        "{stderr}"
    );
    for args in [&["words"][..], &[&id, "--reindex"]] {
        let out = env.output(&[&["search"], args].concat());
        assert_eq!(out.status.code(), Some(1), "{args:?}");
    }
}

#[test]
fn a_clone_that_is_not_indexed_is_not_said_to_be_missing() {
    let env = Env::new();
    env.add_unindexed("c/a.md", "# A\n\nwords\n");
    let link = format!("{SERVER}/d/cloned1");
    let (stdout, stderr) = env.run(&["search", &link, "--dir", "c"]);
    assert_eq!(stdout, "");
    assert!(stderr.starts_with("No document on this machine is known to have that link."));
}

#[test]
fn archived_documents_are_found_by_address() {
    let env = Env::new();
    env.add("a.md", "# A\n\nwords\n");
    env.set_remote("a.md", SERVER, "doc1");
    env.archive("a");
    let id = env.local_id("a");
    let local = format!("http://localhost:1/d/{id}");
    for query in [&id, &local, "doc1", &format!("{SERVER}/d/doc1")] {
        let (stdout, stderr) = env.run(&["search", query]);
        assert!(stdout.starts_with("1. A (a.md)"), "{query}: {stdout}");
        assert_eq!(stderr, "", "{query}");
    }
    assert_eq!(env.slugs(&["words"]), [""; 0]);
}

#[test]
fn dir_limits_addresses_too() {
    let env = Env::new();
    env.add("in/a.md", "# A\n\nwords\n");
    env.add("out/b.md", "# B\n\nwords\n");
    env.set_remote("in/a.md", SERVER, "same");
    env.set_remote("out/b.md", SERVER, "same");
    let share_link = format!("{SERVER}/d/same");
    assert_eq!(env.slugs(&[&share_link]).len(), 2);
    for query in ["same", &share_link] {
        assert_eq!(env.slugs(&[query, "--dir", "in"]), ["a"], "{query}");
    }
    let id = env.local_id("b");
    assert_eq!(env.slugs(&[&id, "--dir", "in"]), [""; 0]);
    let url = format!("http://localhost/d/{id}");
    let (stdout, stderr) = env.run(&["search", &url, "--dir", "in"]);
    assert_eq!(stdout, "");
    assert!(stderr.starts_with("That document isn't under in. It is at "));
    assert!(stderr.ends_with("b.md.\n"), "{stderr}");
}

#[test]
fn a_document_not_in_the_index_has_no_ids() {
    let env = Env::new();
    env.add_unindexed("a.md", "# A\n\nwords\n");
    let results = env.json(&["words", "--dir", "."]);
    assert_eq!(results[0]["local_id"], Value::Null);
    assert_eq!(results[0]["doc_id"], Value::Null);
}

#[test]
fn a_url_with_reindex_still_builds_the_index() {
    let env = Env::new();
    env.add("a.md", "# A\n\nwords\n");
    let url = format!("http://localhost/d/{}", env.local_id("a"));
    assert_eq!(env.slugs(&[&url, "--reindex"]), ["a"]);
    assert_eq!(env.status("Documents:"), "1");
}

#[cfg(unix)]
#[test]
fn a_document_that_cannot_be_read_is_still_found_by_address() {
    let env = Env::new();
    env.add("a.md", "# A\n\nwords\n");
    let id = env.local_id("a");
    fs::remove_file(env.file("a.md")).unwrap();
    fs::create_dir(env.file("a.md")).unwrap();
    for query in [id.clone(), format!("http://localhost/d/{id}#x")] {
        let (stdout, stderr) = env.run(&["search", &query]);
        assert_eq!(stdout, "1. a (a.md)\n   (line 1)\n");
        assert_eq!(
            stderr.matches("warning: could not read").count(),
            1,
            "{stderr}"
        );
    }
}
