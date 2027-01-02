//! End-to-end tests of `verso merge` and `verso pack --output` (CLI reference
//! §4 and §14).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BASE: &str = "one\n\ntwo\n\nthree\n";

/// `ours/doc.md` and `theirs/doc.md`, two copies of one document.
struct Env {
    tmp: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let env = Env {
            tmp: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(env.path("ours")).unwrap();
        env.write("ours/doc.md", BASE);
        env.ok(&["new", "ours/doc.md"]);
        env.copy("ours", "theirs");
        env
    }

    fn path(&self, path: &str) -> PathBuf {
        self.tmp.path().join(path)
    }

    fn write(&self, path: &str, text: &str) {
        std::fs::write(self.path(path), text).unwrap();
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.path(path)).unwrap()
    }

    /// Copy the directory `from`, with everything in it, to a new `to`.
    fn copy(&self, from: &str, to: &str) {
        for (path, data) in files(&self.path(from)) {
            let dest = self.path(to).join(path);
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::write(dest, data).unwrap();
        }
    }

    fn run_as(&self, name: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_verso"))
            .args(args)
            .current_dir(self.tmp.path())
            .env("VERSO_HOME", self.path("home"))
            .env("VERSO_DAEMON_PORT", "0")
            .env("VERSO_AUTHOR_NAME", name)
            .env("VERSO_AUTHOR_EMAIL", format!("{name}@example.com"))
            .env_remove("VERSO_AGENT")
            .output()
            .unwrap()
    }

    fn ok_as(&self, name: &str, args: &[&str]) -> String {
        let out = self.run_as(name, args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {stderr}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        self.ok_as("alice", args)
    }

    /// The exit code and stderr of a command that fails.
    fn fails(&self, args: &[&str]) -> (i32, String) {
        let out = self.run_as("alice", args);
        assert!(!out.status.success(), "{args:?} succeeded");
        let stderr = String::from_utf8(out.stderr).unwrap();
        (out.status.code().unwrap(), stderr)
    }

    /// Commit `text` to a copy, and return the new HEAD.
    fn commit(&self, copy: &str, text: &str) -> String {
        let doc = format!("{copy}/doc.md");
        self.write(&doc, text);
        // As the document's own author: its config.toml has one.
        self.ok(&["commit", "-m", "edit", &doc]);
        self.head(copy)
    }

    fn head(&self, copy: &str) -> String {
        self.read(&format!("{copy}/.verso.doc/HEAD"))
            .trim()
            .to_string()
    }
}

/// Every file under `dir` by relative path, except lock files.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for entry in std::fs::read_dir(d).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.file_name().unwrap() != "lock" {
                let relative = path.strip_prefix(dir).unwrap().to_path_buf();
                out.insert(relative, std::fs::read(&path).unwrap());
            }
        }
    }
    out
}

/// A bundle and a directory with the same content merge to the same files and
/// the same output, whichever way the two copies are related.
#[test]
fn a_bundle_and_a_directory_give_the_same_result() {
    let diverged = "Merged ";
    for (ours, theirs, expected) in [
        (None, None, "No revision changes"),
        (Some("ONE\n\ntwo\n\nthree\n"), None, "No revision changes"),
        (None, Some("one\n\ntwo\n\nTHREE\n"), "Fast-forward: "),
        (
            Some("ONE\n\ntwo\n\nthree\n"),
            Some("one\n\ntwo\n\nTHREE\n"),
            diverged,
        ),
    ] {
        let env = Env::new();
        if let Some(text) = ours {
            env.commit("ours", text);
        }
        if let Some(text) = theirs {
            env.commit("theirs", text);
        }
        env.ok(&[
            "comment",
            "theirs/doc.md",
            "add",
            "a comment",
            "--line",
            "3",
        ]);
        env.ok(&["suggest", "theirs/doc.md", "create", "--line", "3", "TWO"]);
        let bob = r#"{"id":"5ff860bf1190596c","name":"Bob","email":"bob@example.com"}"#;
        let contributors = env.read("theirs/.verso.doc/contributors.jsonl");
        env.write(
            "theirs/.verso.doc/contributors.jsonl",
            &format!("{contributors}{bob}\n"),
        );
        env.ok(&["pack", "theirs/doc.md", "--output", "theirs.verso"]);

        env.copy("ours", "ours2");
        let (old, other) = (env.head("ours"), env.head("theirs"));
        let from_dir = env.ok(&["merge", "ours/doc.md", "--from", "theirs"]);
        let from_bundle = env.ok(&["merge", "ours2/doc.md", "--from", "theirs.verso"]);
        assert!(from_dir.contains(expected), "{from_dir}");
        assert_eq!(from_dir, from_bundle);
        let (a, b) = (files(&env.path("ours")), files(&env.path("ours2")));
        assert_eq!(a, b, "{expected}");

        let head = env.head("ours");
        match expected {
            "No revision changes" => assert_eq!(head, old),
            "Fast-forward: " => assert_eq!(head, other),
            _ => assert_eq!(env.read("ours/doc.md"), "ONE\n\ntwo\n\nTHREE\n"),
        }
        let contributors = env.read("ours/.verso.doc/contributors.jsonl");
        assert!(contributors.contains("bob@example.com"), "{contributors}");
        let comments = env.ok(&["comment", "ours/doc.md", "list"]);
        assert!(comments.contains("a comment"), "{comments}");

        // The suggestion follows HEAD, so it can be applied.
        let records = env.read("ours/.verso.doc/comments.jsonl");
        let suggestion = records
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .rfind(|r| r["type"] == "suggestion")
            .unwrap();
        assert_eq!(suggestion["anchor"]["rev"], head.as_str());

        // Merging again changes nothing.
        let again = env.ok(&["merge", "ours/doc.md", "--from", "theirs"]);
        assert!(again.contains("No revision changes"), "{again}");
        assert_eq!(files(&env.path("ours")), a);
    }
}

#[test]
fn a_revision_that_is_an_ancestor_or_a_descendant_needs_no_merge_revision() {
    let env = Env::new();
    let old = env.head("ours");
    let new = env.commit("ours", "one\n\ntwo\n\nthree\n\nfour\n");
    let before = files(&env.path("ours"));
    for rev in [&old[..12], &new[..12], &old.to_uppercase()] {
        let out = env.ok(&["merge", "ours/doc.md", rev]);
        assert!(out.contains("No revision changes"), "{out}");
        assert_eq!(files(&env.path("ours")), before);
    }

    // Behind, as after a `verso pull` that stored revisions it didn't apply.
    env.write("ours/.verso.doc/HEAD", &format!("{old}\n"));
    env.write("ours/doc.md", BASE);
    let out = env.ok(&["merge", "ours/doc.md", &new[..12]]);
    assert_eq!(
        out,
        format!("Fast-forward: {} -> {}\n", &old[..12], &new[..12])
    );
    assert_eq!(files(&env.path("ours")), before);
}

#[test]
fn usage_errors_exit_with_2() {
    let env = Env::new();
    let head = env.head("ours");
    let before = files(&env.path("ours"));
    for (args, expected) in [
        (
            vec!["merge", "ours/doc.md", &head, "--from", "theirs"],
            "not both",
        ),
        (vec!["merge", &head, "--from", "theirs"], "not both"),
        (vec!["merge", "ours/doc.md", "theirs"], "use --from"),
        (vec!["merge", "ours/doc.md", "./theirs/"], "use --from"),
        (vec!["merge", "ours/doc.md", "no-such-dir"], "use --from"),
        (vec!["merge", "ours/doc.md"], "missing <rev_id>"),
        (vec!["merge", "theirs", &head], "expected a .md file"),
        (vec!["merge"], "required"),
        (
            vec!["bundle-pull", "ours/doc.md", "x.verso"],
            "unrecognized subcommand",
        ),
        (
            vec!["bundle-push", "ours/doc.md", "x.verso"],
            "unrecognized subcommand",
        ),
    ] {
        let (code, stderr) = env.fails(&args);
        assert_eq!(code, 2, "{args:?}: {stderr}");
        assert!(stderr.contains(expected), "{args:?}: {stderr}");
    }
    assert_eq!(files(&env.path("ours")), before);
}

/// With `--from` too, the file may be left out.
#[test]
fn the_document_is_inferred() {
    let env = Env::new();
    let head = env.commit("theirs", "one\n\ntwo\n\nTHREE\n");
    let out = Command::new(env!("CARGO_BIN_EXE_verso"))
        .args(["merge", "--from", "../theirs"])
        .current_dir(env.path("ours"))
        .env("VERSO_HOME", env.path("home"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(env.head("ours"), head);
}

/// Uncommitted edits stop a merge that would change the text, before anything
/// is imported, but not one that only brings comments.
#[test]
fn uncommitted_edits_are_kept() {
    let env = Env::new();
    env.ok(&["comment", "theirs/doc.md", "add", "hello", "--line", "1"]);
    let edited = "one\n\ntwo\n\nthree\n\nuncommitted\n";
    env.write("ours/doc.md", edited);
    let out = env.ok(&["merge", "ours/doc.md", "--from", "theirs"]);
    assert!(out.contains("No revision changes"), "{out}");
    assert_eq!(env.read("ours/doc.md"), edited);
    let comments = env.ok(&["comment", "ours/doc.md", "list"]);
    assert!(comments.contains("hello"), "{comments}");

    env.commit("theirs", "one\n\ntwo\n\nTHREE\n");
    env.ok(&["pack", "theirs/doc.md", "--output", "theirs.verso"]);
    let before = files(&env.path("ours"));
    for from in ["theirs", "theirs.verso"] {
        let (code, stderr) = env.fails(&["merge", "ours/doc.md", "--from", from]);
        assert_eq!(code, 1);
        assert!(stderr.contains("uncommitted changes"), "{stderr}");
        assert_eq!(files(&env.path("ours")), before);
    }
}

/// Assets come along, so the merged document can be packed and sent back.
#[test]
fn assets_are_imported() {
    let env = Env::new();
    env.copy("ours", "ours2");
    env.commit("ours2", "ONE\n\ntwo\n\nthree\n");
    std::fs::create_dir(env.path("theirs/assets")).unwrap();
    env.write("theirs/assets/a.png", "picture");
    env.commit("theirs", "one\n\ntwo\n\nthree\n\n![a](assets/a.png)\n");
    env.ok(&["pack", "theirs/doc.md", "--output", "theirs.verso"]);

    // A fast-forward, then a merge revision.
    for ours in ["ours", "ours2"] {
        let doc = format!("{ours}/doc.md");
        env.ok(&["merge", &doc, "--from", "theirs.verso"]);
        assert_eq!(env.read(&format!("{ours}/assets/a.png")), "picture");
        env.ok(&["pack", &doc, "--output", "back.verso"]);
        env.ok(&["validate", &doc]);
    }
    let out = env.ok(&["merge", "theirs/doc.md", "--from", "back.verso"]);
    assert!(out.contains("Fast-forward"), "{out}");
}

/// A bad asset blob is refused before anything is imported (spec §23.6).
#[test]
fn a_corrupt_asset_blob_is_refused() {
    let env = Env::new();
    env.commit("theirs", "one\n\ntwo\n\nTHREE\n");
    let blob = format!("theirs/.verso.doc/asset-blobs/{}", "a".repeat(64));
    std::fs::create_dir_all(env.path("theirs/.verso.doc/asset-blobs")).unwrap();
    env.write(&blob, "not what the name says");
    let (_, stderr) = env.fails(&["pack", "theirs/doc.md", "--output", "theirs.verso"]);
    assert!(stderr.contains("is corrupted"), "{stderr}");
    bundle_by_hand(&env);
    let before = files(&env.path("ours"));
    for from in ["theirs", "theirs.verso"] {
        let (_, stderr) = env.fails(&["merge", "ours/doc.md", "--from", from]);
        assert!(stderr.contains("corrupt asset blob"), "{stderr}");
        assert_eq!(files(&env.path("ours")), before);
    }
}

#[test]
fn a_directory_with_several_documents() {
    let env = Env::new();
    let head = env.commit("theirs", "one\n\ntwo\n\nTHREE\n");
    env.ok(&["new", "theirs/a.md"]);
    env.ok(&["new", "theirs/z.md"]);
    let (_, stderr) = env.fails(&["merge", "theirs/a.md", "--from", "theirs"]);
    assert!(stderr.contains("with itself"), "{stderr}");

    // The one with the same name, or none.
    env.ok(&["merge", "ours/doc.md", "--from", "theirs"]);
    assert_eq!(env.head("ours"), head);
    env.ok(&["new", "ours/other.md"]);
    let (_, stderr) = env.fails(&["merge", "ours/other.md", "--from", "theirs"]);
    assert!(stderr.contains("a, doc, z"), "{stderr}");
}

#[test]
fn a_source_that_is_no_copy_of_a_document() {
    let env = Env::new();
    std::fs::create_dir(env.path("empty")).unwrap();
    env.write("text.verso", "not a bundle");
    for (from, expected) in [
        ("empty", "not a verso document"),
        ("missing", "no bundle or directory at missing"),
        ("text.verso", "text.verso"),
        ("theirs/doc.md", "give the directory"),
        ("ours", "with itself"),
    ] {
        let (code, stderr) = env.fails(&["merge", "ours/doc.md", "--from", from]);
        assert_eq!(code, 1);
        assert!(stderr.contains(expected), "{from}: {stderr}");
    }
}

#[test]
fn pack_output_replaces_a_bundle_but_not_the_document() {
    let env = Env::new();
    env.write("out.verso", "an older bundle");
    env.ok(&["pack", "ours/doc.md", "--output", "out.verso"]);
    assert!(!env.path("ours/doc.verso").exists());
    std::fs::create_dir(env.path("new")).unwrap();
    std::fs::rename(env.path("out.verso"), env.path("new/doc.verso")).unwrap();
    env.ok(&["unpack", "new/doc.verso"]);
    assert_eq!(env.head("new"), env.head("ours"));

    let (_, stderr) = env.fails(&["pack", "ours/doc.md", "--output", "ours/doc.md"]);
    assert!(stderr.contains("is the document itself"), "{stderr}");
    assert_eq!(env.read("ours/doc.md"), BASE);
    let head = "ours/.verso.doc/HEAD";
    let before = env.read(head);
    let (_, stderr) = env.fails(&["pack", "ours/doc.md", "--output", head]);
    assert!(stderr.contains("inside the document's store"), "{stderr}");
    assert_eq!(env.read(head), before);
}

/// Replace `old` in `theirs`' HEAD revision, with a revision ID that matches, as
/// someone crafting a bundle would.
fn craft_revision(env: &Env, old: &str, new: &str) {
    use sha2::{Digest, Sha256};
    let rev = env.read(&format!("theirs/.verso.doc/objects/{}", env.head("theirs")));
    let rev = rev.replace(old, new);
    let (preimage, _) = rev.split_once("created-at:").unwrap();
    let id = hex::encode(Sha256::digest(preimage));
    env.write(&format!("theirs/.verso.doc/objects/{id}"), &rev);
    env.write("theirs/.verso.doc/HEAD", &format!("{id}\n"));
}

fn craft_content_hash(env: &Env, content_hash: &str) {
    let rev = env.read(&format!("theirs/.verso.doc/objects/{}", env.head("theirs")));
    let mut lines = rev.lines();
    let old = lines.find_map(|l| l.strip_prefix("content-hash:")).unwrap();
    craft_revision(env, old, content_hash);
}

/// Write `theirs` to `theirs.verso` as it is, which `verso pack` might refuse.
fn bundle_by_hand(env: &Env) {
    let bundle = std::fs::File::create(env.path("theirs.verso")).unwrap();
    let encoder = zstd::Encoder::new(bundle, 3).unwrap().auto_finish();
    let mut tar = tar::Builder::new(encoder);
    let mut entries = files(&env.path("theirs/.verso.doc"));
    let manifest = br#"{"format":"verso-bundle","format_version":"1.1"}"#;
    entries.insert("manifest.json".into(), manifest.to_vec());
    for (path, data) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, path, data.as_slice()).unwrap();
    }
    drop(tar);
}

/// A revision can't name a file outside the store as its content.
#[test]
fn a_crafted_content_hash_reads_no_other_file() {
    let env = Env::new();
    env.write("secret.txt", "secret");
    env.commit("theirs", "one\n\ntwo\n\nTHREE\n");
    let secret = env.path("secret.txt");
    craft_content_hash(&env, secret.to_str().unwrap());
    bundle_by_hand(&env);

    let before = files(&env.path("ours"));
    for from in ["theirs", "theirs.verso"] {
        let (_, stderr) = env.fails(&["merge", "ours/doc.md", "--from", from]);
        assert!(stderr.contains("missing content blob"), "{stderr}");
        assert_eq!(files(&env.path("ours")), before);
    }
    let (_, stderr) = env.fails(&["unpack", "theirs.verso"]);
    assert!(stderr.contains("missing content blob"), "{stderr}");
    assert!(!env.path("theirs.md").exists());
}

/// Whatever is wrong with the other copy, the store stays as it was.
#[test]
fn a_damaged_copy_is_refused_before_the_import() {
    type Damage = fn(&Env, &str);
    let cases: [(&str, Damage); 9] = [
        ("no content blob for an older revision", |env, middle| {
            let rev = env.read(&format!("theirs/.verso.doc/objects/{middle}"));
            let mut lines = rev.lines();
            let hash = lines.find_map(|l| l.strip_prefix("content-hash:")).unwrap();
            std::fs::remove_file(env.path(&format!("theirs/.verso.doc/objects/{hash}"))).unwrap();
        }),
        ("a corrupt object", |env, _| {
            let path = format!("theirs/.verso.doc/objects/{}", "a".repeat(64));
            env.write(&path, "not what the name says");
        }),
        ("text that isn't UTF-8", |env, _| {
            use sha2::{Digest, Sha256};
            let text = b"\xff\n";
            let hash = hex::encode(Sha256::digest(text));
            let path = format!("theirs/.verso.doc/objects/{hash}");
            std::fs::write(env.path(&path), text).unwrap();
            craft_content_hash(env, &hash);
        }),
        ("a revision as content", |env, middle| {
            craft_content_hash(env, middle);
        }),
        (
            "a content blob as the parent of a detached revision",
            |env, _| {
                // Without touching HEAD, whose history is checked anyway.
                let head = env.head("theirs");
                let rev = env.read(&format!("theirs/.verso.doc/objects/{head}"));
                let field = |name| rev.lines().find_map(|l| l.strip_prefix(name)).unwrap();
                craft_revision(env, field("parent:"), field("content-hash:"));
                env.write("theirs/.verso.doc/HEAD", &format!("{head}\n"));
            },
        ),
        ("bad contributors", |env, _| {
            env.write("theirs/.verso.doc/contributors.jsonl", "{\n");
        }),
        ("comments that aren't UTF-8", |env, _| {
            std::fs::write(env.path("theirs/.verso.doc/comments.jsonl"), b"\xff\n").unwrap();
        }),
        ("a path as HEAD", |env, _| {
            let path = env.path("ours/doc.md");
            env.write("theirs/.verso.doc/HEAD", path.to_str().unwrap());
        }),
        ("a directory as HEAD", |env, _| {
            std::fs::remove_file(env.path("theirs/.verso.doc/HEAD")).unwrap();
            std::fs::create_dir(env.path("theirs/.verso.doc/HEAD")).unwrap();
        }),
    ];
    for (name, damage) in cases {
        let env = Env::new();
        let middle = env.commit("theirs", "one\n\ntwo\n\nTHREE\n");
        env.commit("theirs", "one\n\nTWO\n\nTHREE\n");
        env.ok(&["comment", "theirs/doc.md", "add", "hello", "--line", "1"]);
        damage(&env, &middle);
        let before = files(&env.path("ours"));
        let (code, stderr) = env.fails(&["merge", "ours/doc.md", "--from", "theirs"]);
        assert_eq!(code, 1, "{name}: {stderr}");
        if name.contains("text") {
            let expected = format!("revision {} is not valid UTF-8", env.head("theirs"));
            assert!(stderr.contains(&expected), "{stderr}");
        }
        assert_eq!(files(&env.path("ours")), before, "{name}");
    }
}

/// A FIFO in the other copy fails the merge instead of blocking it.
#[cfg(unix)]
#[test]
fn a_fifo_is_refused() {
    for path in [
        "theirs/.verso.doc/HEAD",
        "theirs/.verso.doc/comments.jsonl",
        "theirs/.verso.doc/contributors.jsonl",
        "theirs/.verso.doc/lock",
        "fifo.verso",
    ] {
        let env = Env::new();
        env.commit("theirs", "one\n\ntwo\n\nTHREE\n");
        let _ = std::fs::remove_file(env.path(path));
        let made = Command::new("mkfifo").arg(env.path(path)).status().unwrap();
        assert!(made.success());
        let from = path.split('/').next().unwrap();
        let before = files(&env.path("ours"));
        let (_, stderr) = env.fails(&["merge", "ours/doc.md", "--from", from]);
        assert!(stderr.contains("not a "), "{path}: {stderr}");
        assert_eq!(files(&env.path("ours")), before);
    }
}

/// A directory can't pass off another document's files as its own.
#[cfg(unix)]
#[test]
fn symlinks_in_a_copy_are_not_followed() {
    use std::os::unix::fs::symlink;
    for name in [
        "",
        "objects",
        "asset-blobs",
        "HEAD",
        "config.toml",
        "contributors.jsonl",
        "comments.jsonl",
        "lock",
    ] {
        let env = Env::new();
        env.ok(&["comment", "theirs/doc.md", "add", "private", "--line", "1"]);
        let path = env.path("theirs/.verso.doc").join(name);
        // `join("")` ends in a slash, which would follow the link.
        let path = path.components().collect::<PathBuf>();
        if path.exists() {
            std::fs::rename(&path, env.path("elsewhere")).unwrap();
        }
        // For `lock`, this may dangle.
        symlink(env.path("elsewhere"), &path).unwrap();
        let existed = env.path("elsewhere").exists();
        let before = files(&env.path("ours"));
        let (_, stderr) = env.fails(&["merge", "ours/doc.md", "--from", "theirs"]);
        assert!(stderr.contains("is a symbolic link"), "{name}: {stderr}");
        assert_eq!(files(&env.path("ours")), before);
        assert_eq!(env.path("elsewhere").exists(), existed);
    }

    // The path the user gives may be one.
    let env = Env::new();
    symlink(env.path("theirs"), env.path("link")).unwrap();
    env.ok(&["merge", "ours/doc.md", "--from", "link"]);
}

/// Nothing next to the output is written through or replaced, and the bundle
/// isn't left private to the user.
#[cfg(unix)]
#[test]
fn pack_leaves_files_next_to_the_output_alone() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let env = Env::new();
    symlink(env.path("ours/doc.md"), env.path("a.verso.tmp")).unwrap();
    env.write("b.verso.tmp", "mine");
    env.ok(&["pack", "ours/doc.md", "--output", "a.verso"]);
    env.ok(&["pack", "ours/doc.md", "--output", "b.verso"]);
    assert_eq!(env.read("ours/doc.md"), BASE);
    assert_eq!(env.read("b.verso.tmp"), "mine");

    env.write("ordinary", "");
    let mode = |path| env.path(path).metadata().unwrap().permissions().mode();
    assert_eq!(mode("a.verso"), mode("ordinary"));

    // A failed pack leaves no temporary file.
    std::fs::create_dir_all(env.path("out/dir.verso")).unwrap();
    env.fails(&["pack", "ours/doc.md", "--output", "out/dir.verso"]);
    assert_eq!(std::fs::read_dir(env.path("out")).unwrap().count(), 1);
}

/// A bundle can have any name, but unpacking must not write over it.
#[test]
fn a_bundle_with_another_extension() {
    let env = Env::new();
    let head = env.commit("theirs", "one\n\ntwo\n\nTHREE\n");
    env.ok(&["pack", "theirs/doc.md", "--output", "transfer.md"]);
    env.ok(&["merge", "ours/doc.md", "--from", "transfer.md"]);
    assert_eq!(env.head("ours"), head);

    let before = std::fs::read(env.path("transfer.md")).unwrap();
    let (_, stderr) = env.fails(&["unpack", "transfer.md"]);
    assert!(stderr.contains("rename the bundle"), "{stderr}");
    assert_eq!(std::fs::read(env.path("transfer.md")).unwrap(), before);
    assert!(!env.path(".verso.transfer").exists());

    // Nothing is written to this one, whoever's it is.
    std::fs::write(env.path("manifest.json"), "mine").unwrap();
    std::fs::rename(env.path("transfer.md"), env.path("transfer.verso")).unwrap();
    env.ok(&["unpack", "transfer.verso"]);
    assert_eq!(env.read("manifest.json"), "mine");
    env.ok(&["unpack", "transfer.verso", "--force"]);
    assert_eq!(env.read("manifest.json"), "mine");
}

#[test]
fn a_missing_working_copy_is_written_again() {
    let env = Env::new();
    env.commit("theirs", "one\n\ntwo\n\nTHREE\n");
    std::fs::remove_file(env.path("ours/doc.md")).unwrap();
    env.ok(&["merge", "ours/doc.md", "--from", "theirs"]);
    assert_eq!(env.read("ours/doc.md"), "one\n\ntwo\n\nTHREE\n");
}

/// A path as a bundle's HEAD is refused, not opened.
#[cfg(unix)]
#[test]
fn unpack_does_not_open_a_path_in_head() {
    let env = Env::new();
    let fifo = env.path("fifo");
    let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(made.success());
    env.write("theirs/.verso.doc/HEAD", fifo.to_str().unwrap());
    bundle_by_hand(&env);
    let (_, stderr) = env.fails(&["unpack", "theirs.verso"]);
    assert!(stderr.contains("invalid HEAD"), "{stderr}");
    assert!(!env.path(".verso.theirs").exists());
}
