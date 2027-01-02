//! End-to-end tests of which images a document records (spec §23.3). The forms
//! themselves are covered by `spec/fixtures/assets.json`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use verso_core::objects::{compute_asset_hash, AssetEntry, Revision};
use verso_core::store::Store;

/// Images with a title, by reference, in angle brackets, percent-encoded, in
/// HTML without quotes, and with parentheses in the name.
const TEXT: &str = "# Pictures

![a](assets/a.png \"T\") ![b] ![c](<assets/c d.png>) ![e](assets/e%20f.png)

<p>
<img src=assets/g.png>
</p>

![h](assets/h(1).png)

[b]: ./assets/b.png
";
const IMAGES: [&str; 6] = [
    "assets/a.png",
    "assets/b.png",
    "assets/c d.png",
    "assets/e f.png",
    "assets/g.png",
    "assets/h(1).png",
];

struct Env(tempfile::TempDir);

impl Env {
    fn new() -> Self {
        Env(tempfile::tempdir().unwrap())
    }

    fn path(&self, path: &str) -> PathBuf {
        self.0.path().join(path)
    }

    fn write(&self, path: &str, data: impl AsRef<[u8]>) {
        let path = self.path(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }

    fn write_images(&self, dir: &str) {
        for image in IMAGES {
            self.write(&format!("{dir}/{image}"), image);
        }
    }

    fn run(&self, dir: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_verso"))
            .args(args)
            .current_dir(self.path(dir))
            .env("VERSO_HOME", self.path("home"))
            .env("VERSO_DAEMON_PORT", "0")
            .env("VERSO_AUTHOR_NAME", "Test")
            .env("VERSO_AUTHOR_EMAIL", "test@example.com")
            .env_remove("VERSO_AGENT")
            .output()
            .unwrap()
    }

    /// Run a command that must succeed, and return its stdout and stderr.
    fn ok(&self, dir: &str, args: &[&str]) -> (String, String) {
        let out = self.run(dir, args);
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(out.status.success(), "{args:?}: {stderr}");
        (String::from_utf8(out.stdout).unwrap(), stderr)
    }

    fn head(&self, doc: &str) -> Revision {
        head(&self.path(doc))
    }

    fn assert_images(&self, dir: &str) {
        for image in IMAGES {
            let file = std::fs::read(self.path(dir).join(image));
            assert_eq!(file.unwrap(), image.as_bytes(), "{image}");
        }
    }

    /// Whether `verso status` says that a commit would record something.
    fn is_modified(&self, dir: &str) -> bool {
        let (status, _) = self.ok(dir, &["status", "doc.md"]);
        let line = |state| format!("Working copy: {state}");
        let modified = status.lines().any(|l| l == line("modified"));
        assert!(
            modified
                || status.lines().any(|l| l == line("clean"))
                || status.contains(&line("nothing to commit, but")),
            "{status}"
        );
        modified
    }
}

fn head(doc: &Path) -> Revision {
    let store = Store::open_for_file(doc).unwrap();
    let head = store.read_head().unwrap().unwrap();
    store.read_revision(&head).unwrap()
}

fn paths(rev: &Revision) -> Vec<&str> {
    rev.assets.iter().map(|asset| asset.path.as_str()).collect()
}

fn entry(path: &str, data: &str) -> AssetEntry {
    let (hash, size) = compute_asset_hash(data.as_bytes());
    AssetEntry {
        path: path.to_string(),
        hash,
        size,
    }
}

/// Put a revision with these assets on top of HEAD, as another program or an old
/// version can record them.
fn record(doc: &Path, assets: &[AssetEntry], blobs: &[&str]) -> Revision {
    let store = Store::open_for_file(doc).unwrap();
    let mut rev = head(doc);
    rev.parents = vec![rev.rev_id.clone()];
    rev.assets = assets.to_vec();
    rev.rev_id = Revision::compute_id(
        &rev.parents,
        &rev.contributor,
        rev.message.as_deref(),
        &rev.content_hash,
        &rev.assets,
    );
    for blob in blobs {
        let hash = compute_asset_hash(blob.as_bytes()).0;
        store.store_asset_blob(&hash, blob.as_bytes()).unwrap();
    }
    store.store_revision(&rev).unwrap();
    store.write_head(&rev.rev_id).unwrap();
    rev
}

#[test]
fn images_in_every_form_survive_gc_and_a_bundle() {
    let env = Env::new();
    env.write_images("a");
    env.write("a/doc.md", TEXT);
    let (_, warnings) = env.ok("a", &["new", "doc.md"]);
    assert_eq!(warnings, "");
    assert_eq!(paths(&env.head("a/doc.md")), IMAGES);
    assert!(!env.is_modified("a"));
    env.ok("a", &["validate", "doc.md", "--strict"]);

    let (out, _) = env.ok("a", &["gc", "--assets", "--yes", "doc.md"]);
    assert_eq!(out, "No asset blobs to prune.\n");
    std::fs::create_dir(env.path("b")).unwrap();
    env.ok("a", &["pack", "doc.md", "--output", "../b/doc.verso"]);
    env.ok("b", &["unpack", "doc.verso"]);
    env.assert_images("b");
    assert!(!env.is_modified("b"));
    env.ok("b", &["validate", "doc.md", "--strict"]);
}

/// A new title on a recorded image used to drop the image, and then `gc` its file.
#[test]
fn a_title_does_not_drop_a_recorded_image() {
    let env = Env::new();
    env.write("doc.md", "![a](assets/a.png)\n");
    env.write("assets/a.png", "a");
    env.ok(".", &["new", "doc.md"]);
    env.write("doc.md", "![a](assets/a.png \"A\")\n");
    let (status, _) = env.ok(".", &["status", "doc.md"]);
    assert!(!status.contains("de-referenced"), "{status}");
    env.ok(".", &["commit", "doc.md"]);
    env.ok(".", &["gc", "--assets", "--yes", "doc.md"]);
    assert_eq!(env.head("doc.md").assets, [entry("assets/a.png", "a")]);
    env.ok(".", &["validate", "doc.md", "--strict"]);
}

/// Both replicas get the same merge revision, with the images of both sides.
#[test]
fn a_merge_keeps_images_in_every_form() {
    let env = Env::new();
    let base = format!("start\n\n{TEXT}\nend\n");
    env.write_images("a");
    env.write("a/doc.md", &base);
    env.ok("a", &["new", "doc.md"]);
    std::fs::create_dir(env.path("b")).unwrap();
    env.ok("a", &["pack", "doc.md", "--output", "../b/doc.verso"]);
    env.ok("b", &["unpack", "doc.verso"]);

    env.write("a/assets/left.png", "left");
    env.write(
        "a/doc.md",
        base.replace("start", "![l](assets/left.png 'L')"),
    );
    env.ok("a", &["commit", "doc.md"]);
    env.write("b/assets/right side.png", "right");
    env.write(
        "b/doc.md",
        base.replace("end", "![r](assets/right%20side.png)"),
    );
    env.ok("b", &["commit", "doc.md"]);
    for copy in ["a", "b"] {
        env.ok(
            copy,
            &["pack", "doc.md", "--output", &format!("../{copy}.verso")],
        );
    }

    env.ok("a", &["merge", "doc.md", "--from", "../b.verso"]);
    env.ok("b", &["merge", "doc.md", "--from", "../a.verso"]);
    let merged = env.head("a/doc.md");
    assert_eq!(merged.parents.len(), 2);
    assert_eq!(merged.rev_id, env.head("b/doc.md").rev_id);
    let mut expected = IMAGES.to_vec();
    expected.extend(["assets/left.png", "assets/right side.png"]);
    assert_eq!(paths(&merged), expected);
    for copy in ["a", "b"] {
        env.assert_images(copy);
        assert!(!env.is_modified(copy));
    }
}

/// A document from before v0.1.0, which read references otherwise, gets one
/// more revision, and none after it. Its old revision stays as it is.
#[test]
fn an_old_document_gains_at_most_one_revision() {
    let recorded = |path: &str| entry(path, path);
    for (text, old, new) in [
        // The same before and now.
        (
            "![a](assets/a.png) <img src=\"assets/b.png\">\n",
            vec!["assets/a.png", "assets/b.png"],
            vec!["assets/a.png", "assets/b.png"],
        ),
        (
            "![a](assets/./a.png)\n",
            vec!["assets/./a.png"],
            vec!["assets/./a.png"],
        ),
        (
            "![a](assets/a.png \"T\") ![b](assets/b.png)\n",
            vec!["assets/b.png"],
            vec!["assets/a.png", "assets/b.png"],
        ),
        // In code, with a `.` segment, and a file with `%20` in its name, which
        // is `%2520` now.
        (
            "`![a](assets/a.png)` ![d](assets/./d.png) ![c](assets/c%20d.png)\n",
            vec!["assets/./d.png", "assets/a.png", "assets/c%20d.png"],
            vec!["assets/d.png"],
        ),
    ] {
        let env = Env::new();
        for path in old.iter().chain(&new) {
            env.write(path, path.replace("/./", "/"));
        }
        env.write("doc.md", text);
        env.ok(".", &["new", "doc.md"]);

        // Put in place what the old version recorded.
        let store = Store::open_for_file(&env.path("doc.md")).unwrap();
        let mut rev = env.head("doc.md");
        rev.assets = old
            .iter()
            .map(|path| recorded(&path.replace("/./", "/")))
            .collect();
        for (asset, path) in rev.assets.iter_mut().zip(&old) {
            store
                .store_asset_blob(&asset.hash, asset.path.as_bytes())
                .unwrap();
            asset.path = path.to_string();
        }
        let message = rev.message.as_deref();
        rev.rev_id = Revision::compute_id(
            &[],
            &rev.contributor,
            message,
            &rev.content_hash,
            &rev.assets,
        );
        store.store_revision(&rev).unwrap();
        store.write_head(&rev.rev_id).unwrap();
        env.ok(".", &["validate", "doc.md"]);

        assert_eq!(env.is_modified("."), old != new, "{text}");
        for _ in 0..2 {
            env.ok(".", &["commit", "doc.md"]);
            let head = env.head("doc.md");
            assert_eq!(paths(&head), new, "{text}");
            if old == new {
                assert_eq!(head.rev_id, rev.rev_id);
            } else {
                assert_eq!(head.parents, [rev.rev_id.clone()]);
            }
            assert!(!env.is_modified("."), "{text}");
        }
        let kept = store.read_revision(&rev.rev_id).unwrap();
        assert_eq!(kept.to_storage_format(), rev.to_storage_format());
        env.ok(".", &["validate", "doc.md"]);
    }
}

#[test]
fn warnings_name_the_decoded_path() {
    let env = Env::new();
    env.write("images/b c.png", "b");
    env.write("assets/x%20y.png", "a file with %20 in its name");
    env.write(
        "doc.md",
        "`![no](assets/code.png)`\n\n![a](assets/gone%20one.png 'T')\n![x](assets/x%20y.png)\n\
         ![b][]\n![up](assets/%2e%2e/up.png) ![n](assets/a%0Ab.png)\n\n[b]: images/b%20c.png\n",
    );
    let (_, warnings) = env.ok(".", &["new", "doc.md"]);
    let lines: Vec<&str> = warnings.lines().collect();
    assert_eq!(
        lines,
        [
            "warning: skipping invalid asset path: assets/../up.png",
            "warning: skipping invalid asset path: assets/a\u{fffd}b.png",
            "warning: referenced asset not found on disk: assets/gone one.png",
            "warning: referenced asset not found on disk: assets/x y.png",
            "warning: image 'images/b c.png' is not in a tracked assets directory",
            "  add \"images\" to [document] assets_dirs to track it",
        ]
    );
    assert_eq!(env.head("doc.md").assets, []);

    let (json, _) = env.ok(".", &["validate", "doc.md", "--json"]);
    let findings: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
    let findings: Vec<_> = findings
        .iter()
        .map(|f| (f["rule"].as_str().unwrap(), f["line"].as_u64().unwrap()))
        .collect();
    assert_eq!(findings, [("V-01", 3), ("V-01", 4)]);

    // How to refer to a file with `%20` in its name.
    env.write("doc.md", "![x](assets/x%2520y.png)\n");
    env.ok(".", &["commit", "doc.md"]);
    assert_eq!(paths(&env.head("doc.md")), ["assets/x%20y.png"]);
}

/// A commit doesn't look in the directories of the images that HEAD has when
/// `assets_dirs` doesn't list them, so `status` doesn't either.
#[test]
fn status_and_commit_look_in_the_same_directories() {
    let env = Env::new();
    env.write("doc.md", "![a](assets/a.png)\n");
    env.write("assets/a.png", "a");
    env.write("assets/b.png", "b");
    env.ok(".", &["new", "doc.md"]);
    let store = Store::open_for_file(&env.path("doc.md")).unwrap();
    let mut config = store.read_config().unwrap();
    config.document.assets_dirs = Some(vec!["media".to_string()]);
    store.write_config(&config).unwrap();
    assert!(!env.is_modified("."));

    env.write("doc.md", "![a](assets/a.png)\n![b](assets/b.png)\n");
    let (status, _) = env.ok(".", &["status", "doc.md"]);
    assert!(!status.contains("Assets:"), "{status}");
    let (_, warnings) = env.ok(".", &["commit", "doc.md"]);
    assert!(
        warnings.contains("image 'assets/b.png' is not in a tracked assets directory"),
        "{warnings}"
    );
    assert_eq!(paths(&env.head("doc.md")), ["assets/a.png"]);
    assert!(!env.is_modified("."));
}

/// Whatever `assets_dirs` says, an entry of HEAD that the text still references
/// stays, also if its path has an empty segment or no directory.
#[test]
fn a_commit_keeps_the_entries_that_the_text_references() {
    let env = Env::new();
    let text = "![a](assets//sub/a.png) ![b](b.png) ![c[^1]](assets/c.png)\n\n[^1]: Note\n";
    env.write("doc.md", text);
    let files = ["assets/c.png", "assets/sub/a.png", "b.png"];
    for file in files {
        env.write(file, file);
    }
    env.ok(".", &["new", "doc.md"]);
    let recorded = ["assets//sub/a.png", "assets/c.png"];
    assert_eq!(paths(&env.head("doc.md")), recorded);

    // The entry without a directory comes from another program: a commit makes
    // one only for a file in an assets directory.
    let mut assets = env.head("doc.md").assets;
    assets.push(entry("b.png", "b.png"));
    record(&env.path("doc.md"), &assets, &["b.png"]);

    let store = Store::open_for_file(&env.path("doc.md")).unwrap();
    let mut config = store.read_config().unwrap();
    config.document.assets_dirs = Some(vec!["media".to_string()]);
    store.write_config(&config).unwrap();
    assert!(!env.is_modified("."));
    env.write("doc.md", format!("{text}\nMore.\n"));
    let (_, warnings) = env.ok(".", &["commit", "doc.md"]);
    assert_eq!(warnings, "");
    let recorded = ["assets//sub/a.png", "assets/c.png", "b.png"];
    assert_eq!(paths(&env.head("doc.md")), recorded);

    // Nor does it change: the user didn't say that these files are for the document.
    let before = env.head("doc.md").assets;
    env.write("b.png", "private");
    env.write("assets/c.png", "private");
    env.write("assets/new.png", "private");
    assert!(!env.is_modified("."), "no commit can record these");
    env.write("doc.md", format!("{text}\n![n](assets/new.png)\n"));
    let (_, warnings) = env.ok(".", &["commit", "doc.md"]);
    let named: Vec<&str> = warnings
        .lines()
        .filter_map(|line| line.strip_prefix("warning: '"))
        .filter_map(|line| line.split_once("' differs from the last revision, but"))
        .map(|(path, _)| path)
        .collect();
    assert_eq!(named, ["assets/c.png", "b.png"], "{warnings}");
    assert!(
        warnings.contains("add \"assets\" to [document] assets_dirs"),
        "{warnings}"
    );
    assert!(
        warnings.contains("image 'assets/new.png' is not in a tracked assets directory"),
        "{warnings}"
    );
    assert_eq!(env.head("doc.md").assets, before);
    assert!(!env.is_modified("."));
    let blob = compute_asset_hash(b"private").0;
    assert!(!store.asset_blob_exists(&blob));

    // Until the user does.
    config.document.assets_dirs = Some(vec!["assets".to_string()]);
    store.write_config(&config).unwrap();
    assert!(env.is_modified("."));
    env.ok(".", &["commit", "doc.md"]);
    assert!(store.asset_blob_exists(&blob));
}

/// An old version recorded `.` segments. It is the same file without them, so its
/// entry stays while the file is missing, and `gc` keeps its contents.
#[test]
fn an_old_entry_with_a_dot_segment_is_kept() {
    let env = Env::new();
    env.write("doc.md", "![a](assets/./a.png)\n");
    env.write("assets/a.png", "a");
    env.ok(".", &["new", "doc.md"]);
    let doc = env.path("doc.md");
    let old = record(&doc, &[entry("assets/./a.png", "a")], &["a"]);

    std::fs::remove_file(env.path("assets/a.png")).unwrap();
    assert!(!env.is_modified("."));
    env.ok(".", &["commit", "doc.md"]);
    assert_eq!(env.head("doc.md").rev_id, old.rev_id);

    env.write("doc.md", "![a](assets/./a.png)\n\nMore.\n");
    env.ok(".", &["commit", "doc.md"]);
    assert_eq!(env.head("doc.md").assets, [entry("assets/a.png", "a")]);
    env.ok(".", &["gc", "--assets", "--yes", "doc.md"]);
    let (json, _) = env.ok(".", &["validate", "doc.md", "--json"]);
    // The contents can be restored.
    assert!(json.contains("V-03"), "{json}");
}

/// A revision can have a path both with and without a `.` segment. Whichever comes
/// first in its list, the file is what the one without it has.
#[test]
fn an_old_entry_with_a_dot_segment_does_not_replace_the_one_without() {
    let env = Env::new();
    let text = "![a](assets/-a.png) ![a](assets/./-a.png) ![b](assets/b.png)\n";
    env.write("a/doc.md", text);
    env.write("a/assets/-a.png", "a");
    env.write("a/assets/b.png", "b");
    env.ok("a", &["new", "doc.md"]);
    let assets = [
        entry("assets/-a.png", "a"),
        entry("assets/./-a.png", "dot"),
        entry("assets/./b.png", "dot"),
        entry("assets/b.png", "b"),
    ];
    let old = record(&env.path("a/doc.md"), &assets, &["a", "b", "dot"]);
    std::fs::create_dir(env.path("b")).unwrap();
    env.ok("a", &["pack", "doc.md", "--output", "../b/doc.verso"]);
    let (_, warnings) = env.ok("b", &["unpack", "doc.verso"]);
    assert_eq!(warnings, "");
    assert!(!env.is_modified("b"));
    let show = ["show", "doc.md", &old.rev_id, "--assets", "--out", "out"];
    let (_, warnings) = env.ok("b", &show);
    assert_eq!(warnings, "");
    for dir in ["b/assets", "b/out/assets"] {
        for (file, contents) in [("-a.png", "a"), ("b.png", "b")] {
            let path = env.path(dir).join(file);
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                contents,
                "{path:?}"
            );
        }
    }
}

/// The rule against `\` is newer than the format. A revision from before it is
/// accepted, but no file gets such a path.
#[test]
fn an_old_entry_with_a_backslash_is_accepted_and_not_restored() {
    let env = Env::new();
    env.write("a/doc.md", "![a](assets/a.png)\n");
    env.write("a/assets/a.png", "a");
    env.ok("a", &["new", "doc.md"]);
    let assets = [entry("assets/a.png", "a"), entry("assets\\..\\b.png", "b")];
    let old = record(&env.path("a/doc.md"), &assets, &["a", "b"]);
    std::fs::create_dir(env.path("b")).unwrap();
    env.ok("a", &["pack", "doc.md", "--output", "../b/doc.verso"]);
    let (_, warnings) = env.ok("b", &["unpack", "doc.verso"]);
    assert_eq!(
        warnings,
        "warning: asset file not restored, because its path has a backslash: assets\\..\\b.png\n"
    );
    let kept = env.head("b/doc.md");
    assert_eq!(kept.to_storage_format(), old.to_storage_format());
    let store = Store::open_for_file(&env.path("b/doc.md")).unwrap();
    assert!(store.asset_blob_exists(&assets[1].hash));
    let files = std::fs::read_dir(env.path("b/assets")).unwrap();
    let files: Vec<_> = files.map(|file| file.unwrap().file_name()).collect();
    assert_eq!(files, ["a.png"]);
}

/// A line that starts with U+FEFF keeps it, unlike the document, so the four
/// spaces after it don't make this a code block.
#[test]
fn validate_reads_the_text_that_a_commit_records() {
    let env = Env::new();
    let text = "\u{feff}Text\r\n\r\n\r\n\r\n\r\n\u{feff}    ![x](assets/x.png)\r\n   \r\n\
                \r\n\r\n\r\n![y](assets/y.png)\r\n";
    env.write("doc.md", text);
    let (_, warnings) = env.ok(".", &["new", "doc.md"]);
    assert_eq!(warnings.lines().count(), 2, "{warnings}");
    // That made the file canonical.
    env.write("doc.md", text);
    let (json, _) = env.ok(".", &["validate", "doc.md", "--json"]);
    let findings: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
    let findings = findings.iter().filter(|f| f["rule"] == "V-01");
    let lines: Vec<_> = findings.map(|f| f["line"].as_u64()).collect();
    assert_eq!(lines, [Some(6), Some(11)], "{json}");
}

/// A path can hold any character, percent-encoded. Windows has no file with this.
#[cfg(unix)]
#[test]
fn no_command_prints_escape_sequences_in_paths() {
    let env = Env::new();
    env.write("doc.md", "Text\n");
    env.write("assets/a\x1b[31mb.png", "a");
    env.ok(".", &["new", "doc.md"]);
    env.write("doc.md", "![a](assets/a%1B%5B31mb.png)\n");
    env.ok(".", &["commit", "doc.md"]);
    env.write("assets/a\x1b[31mb.png", "b");
    env.ok(".", &["commit", "doc.md"]);
    env.write("doc.md", "Text\n");
    env.ok(".", &["commit", "doc.md"]);
    let (log, _) = env.ok(".", &["log", "doc.md"]);
    for change in ['+', '~', '-'] {
        let change = format!("{change}assets/a\u{fffd}[31mb.png");
        assert!(log.contains(&change), "{change}: {log}");
    }
    assert!(!log.contains('\x1b'), "{log:?}");

    // With the file missing, and its contents too.
    env.write("doc.md", "![a](assets/a%1B%5B31mb.png)\n");
    env.ok(".", &["commit", "doc.md"]);
    std::fs::remove_file(env.path("assets/a\x1b[31mb.png")).unwrap();
    let store = Store::open_for_file(&env.path("doc.md")).unwrap();
    let rev = env.head("doc.md");
    std::fs::remove_file(store.asset_blob_path(&rev.assets[0].hash)).unwrap();
    for args in [
        &["show", "doc.md", &rev.rev_id, "--assets"][..],
        &["validate", "doc.md"],
        &["status", "doc.md"],
    ] {
        let out = env.run(".", args);
        let out = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        assert!(out.contains("assets/a\u{fffd}[31mb.png"), "{args:?}: {out}");
        assert!(!out.contains('\x1b'), "{args:?}: {out:?}");
    }
}
