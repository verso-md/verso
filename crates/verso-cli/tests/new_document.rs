//! Integration tests for what `verso new` says and does when the Markdown
//! file does or doesn't exist yet.

use std::path::Path;
use std::process::{Command, Output};

use verso_core::objects::{compute_asset_hash, AssetEntry, Revision};
use verso_core::store::Store;

fn verso(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_verso"))
        .args(args)
        .current_dir(dir)
        .env("VERSO_HOME", dir.join("home"))
        .env("VERSO_AUTHOR_NAME", "Test")
        .env_remove("VERSO_AGENT")
        .env("VERSO_AUTHOR_EMAIL", "test@test.com")
        .output()
        .unwrap()
}

/// Run `verso new <arg>`, which must succeed, and return its stdout.
fn new_document(dir: &Path, arg: &str) -> String {
    let out = verso(dir, &["new", arg]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// The document's HEAD revision.
fn head_revision(md: &Path) -> Revision {
    let store = Store::open_for_file(md).unwrap();
    let head = store.read_head().unwrap().unwrap();
    store.read_revision(&head).unwrap()
}

/// The content recorded in the document's HEAD revision, its first.
fn head_content(md: &Path) -> Vec<u8> {
    let store = Store::open_for_file(md).unwrap();
    let rev = head_revision(md);
    assert!(rev.parents.is_empty());
    store.read_object(&rev.content_hash).unwrap()
}

/// The `Working copy:` line of `verso status`, and the `Assets:` line if it
/// prints one.
fn status(dir: &Path, arg: &str) -> String {
    let out = verso(dir, &["status", arg]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let is_shown = |line: &&str| line.starts_with("Working copy: ") || line.starts_with("Assets: ");
    stdout
        .lines()
        .filter(is_shown)
        .collect::<Vec<_>>()
        .join("\n")
}

fn write_asset(dir: &Path, path: &str, data: &[u8]) {
    let path = dir.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

fn asset_entry(path: &str, data: &[u8]) -> AssetEntry {
    let (hash, size) = compute_asset_hash(data);
    let path = path.to_string();
    AssetEntry { path, hash, size }
}

#[test]
fn adopting_an_existing_file_keeps_its_content() {
    let dir = tempfile::tempdir().unwrap();
    let md = dir.path().join("a.md");
    let text = "# Título\n\nHard break  \nnext line\n\n- item\n";
    std::fs::write(&md, text).unwrap();

    let stdout = new_document(dir.path(), "a.md");
    assert!(
        stdout.starts_with("Now tracking existing file a.md: "),
        "{stdout}"
    );
    assert_eq!(std::fs::read(&md).unwrap(), text.as_bytes());
    assert_eq!(head_content(&md), text.as_bytes());
}

/// The exception `verso new --help` names: text that isn't canonical is
/// normalized, and the file still matches the initial revision.
#[test]
fn adopting_a_non_canonical_file_normalizes_it() {
    let dir = tempfile::tempdir().unwrap();
    let md = dir.path().join("a.md");
    std::fs::write(&md, "# Title \r\n\r\ntext").unwrap();

    let stdout = new_document(dir.path(), "a");
    assert!(
        stdout.starts_with("Now tracking existing file a.md: "),
        "{stdout}"
    );
    assert_eq!(std::fs::read(&md).unwrap(), b"# Title\n\ntext\n");
    assert_eq!(head_content(&md), b"# Title\n\ntext\n");
}

#[test]
fn existing_store_is_refused_and_the_file_is_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let md = dir.path().join("a.md");
    new_document(dir.path(), "a.md");
    // Not canonical, so any rewrite would show.
    std::fs::write(&md, "edited \r\n").unwrap();

    let out = verso(dir.path(), &["new", "a.md"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains(".verso.a/ already exists in "), "{stderr}");
    assert_eq!(std::fs::read(&md).unwrap(), b"edited \r\n");
    assert_eq!(head_content(&md), b"\n");
}

#[test]
fn creating_a_new_file_says_created() {
    let dir = tempfile::tempdir().unwrap();
    let stdout = new_document(dir.path(), "a");
    assert!(stdout.starts_with("Created a.md: "), "{stdout}");
    assert!(dir.path().join("a.md").exists());
}

#[test]
fn help_describes_existing_file_and_store() {
    let dir = tempfile::tempdir().unwrap();
    let out = verso(dir.path(), &["new", "--help"]);
    let help = String::from_utf8(out.stdout).unwrap();
    let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        help.contains("If the file exists, its text is kept"),
        "{help}"
    );
    assert!(
        help.contains("Fails if the document already has a verso store"),
        "{help}"
    );
}

/// A dangling link has no text to adopt, and its target may be anything.
#[cfg(unix)]
#[test]
fn a_dangling_symlink_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("target.md", dir.path().join("a.md")).unwrap();

    let output = verso(dir.path(), &["new", "a.md"]);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success() && stderr.contains("symbolic link"));
    assert!(dir.path().join("a.md").is_symlink());
    assert!(!dir.path().join("target.md").exists());
    assert!(!dir.path().join(".verso.a").exists());
}

#[test]
fn adopting_an_existing_file_records_its_images() {
    let dir = tempfile::tempdir().unwrap();
    let md = dir.path().join("a.md");
    // Out of order and one twice: the list is sorted, with one entry for each.
    let text = "<img src=\"assets/z.png\">\n\n![a](assets/sub/a.png) ![a](./assets/sub/a.png)\n";
    std::fs::write(&md, text).unwrap();
    write_asset(dir.path(), "assets/sub/a.png", b"image a");
    write_asset(dir.path(), "assets/z.png", b"image z");
    write_asset(dir.path(), "assets/unused.png", b"not referenced");

    let out = verso(dir.path(), &["new", "a.md"]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");

    let first = head_revision(&md);
    assert_eq!(head_content(&md), text.as_bytes());
    assert_eq!(
        first.assets,
        [
            asset_entry("assets/sub/a.png", b"image a"),
            asset_entry("assets/z.png", b"image z"),
        ]
    );
    let store = Store::open_for_file(&md).unwrap();
    for (entry, data) in first.assets.iter().zip([b"image a", b"image z"]) {
        assert_eq!(store.read_asset_blob(&entry.hash).unwrap(), data);
    }

    // There is nothing left to commit.
    assert_eq!(status(dir.path(), "a.md"), "Working copy: clean");
    let out = verso(dir.path(), &["commit", "a.md", "-m", "again"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "no changes\n");
    assert_eq!(head_revision(&md).rev_id, first.rev_id);
}

/// An image that can't be recorded doesn't stop `verso new`, and it warns as
/// `verso commit` does.
#[test]
fn adopting_a_file_warns_about_images_it_cannot_record() {
    let dir = tempfile::tempdir().unwrap();
    let text = "![a](assets/gone.png) ![b](images/b.png) ![c](assets/c.png)\n";
    write_asset(dir.path(), "images/b.png", b"image b");
    write_asset(dir.path(), "assets/c.png", b"image c");
    for name in ["a", "quiet", "committed"] {
        let text = if name == "committed" { "" } else { text };
        std::fs::write(dir.path().join(format!("{name}.md")), text).unwrap();
    }

    let out = verso(dir.path(), &["new", "a.md"]);
    assert!(out.status.success());
    let warnings = String::from_utf8(out.stderr).unwrap();
    assert!(
        warnings.contains("warning: referenced asset not found on disk: assets/gone.png"),
        "{warnings}"
    );
    assert!(
        warnings.contains("warning: image 'images/b.png' is not in a tracked assets directory"),
        "{warnings}"
    );
    let recorded = [asset_entry("assets/c.png", b"image c")];
    assert_eq!(head_revision(&dir.path().join("a.md")).assets, recorded);
    // A commit has nothing to record for them either.
    assert_eq!(
        status(dir.path(), "a.md"),
        "Working copy: clean\nAssets: 0 new, 0 modified, 0 de-referenced, 1 missing"
    );

    // `commit` records and says the same.
    new_document(dir.path(), "committed.md");
    std::fs::write(dir.path().join("committed.md"), text).unwrap();
    let out = verso(dir.path(), &["commit", "committed.md", "-m", "text"]);
    assert_eq!(String::from_utf8(out.stderr).unwrap(), warnings);
    let committed = head_revision(&dir.path().join("committed.md"));
    assert_eq!(committed.assets, recorded);

    let out = verso(dir.path(), &["--quiet", "new", "quiet.md"]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
}

/// If an image can't be read, `verso new` tracks nothing and leaves the file as
/// it was.
#[cfg(unix)]
#[test]
fn an_unreadable_image_leaves_the_file_untracked() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let md = dir.path().join("a.md");
    std::fs::write(&md, "![a](assets/a.png) \r\n").unwrap();
    write_asset(dir.path(), "assets/a.png", b"image a");
    let image = dir.path().join("assets/a.png");
    std::fs::set_permissions(&image, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&image).is_ok() {
        return; // root can read anything
    }

    let out = verso(dir.path(), &["new", "a.md"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("assets/a.png"), "{stderr}");
    assert!(!dir.path().join(".verso.a").exists());
    assert_eq!(std::fs::read(&md).unwrap(), b"![a](assets/a.png) \r\n");

    // Nor does `status` call a document clean if it can't tell.
    let readable = std::fs::Permissions::from_mode(0o644);
    std::fs::set_permissions(&image, readable).unwrap();
    new_document(dir.path(), "a.md");
    std::fs::set_permissions(&image, std::fs::Permissions::from_mode(0o000)).unwrap();
    let out = verso(dir.path(), &["status", "a.md"]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("Working copy: unknown\n"), "{stdout}");
}

/// `verso new` used to leave the images out of the first revision. Such a
/// revision stays as it is, and the next commit records them.
#[test]
fn a_first_revision_without_its_images_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let md = dir.path().join("a.md");
    std::fs::write(&md, "![a](assets/a.png)\n").unwrap();
    new_document(dir.path(), "a.md");
    // The old `verso new` made this same revision if the image was there.
    write_asset(dir.path(), "assets/a.png", b"image a");
    let first = head_revision(&md);
    assert_eq!(first.assets, []);
    let without_assets = Revision::compute_id(
        &[],
        &first.contributor,
        Some("Initial revision"),
        &first.content_hash,
        &[],
    );
    assert_eq!(first.rev_id, without_assets);

    assert_eq!(
        status(dir.path(), "a.md"),
        "Working copy: modified\nAssets: 1 new, 0 modified, 0 de-referenced, 0 missing"
    );
    assert_eq!(head_revision(&md).rev_id, first.rev_id);

    let out = verso(dir.path(), &["commit", "a.md", "-m", "images"]);
    assert!(out.status.success());
    let second = head_revision(&md);
    assert_eq!(second.parents, std::slice::from_ref(&first.rev_id));
    assert_eq!(second.assets, [asset_entry("assets/a.png", b"image a")]);
    let store = Store::open_for_file(&md).unwrap();
    assert_eq!(store.read_revision(&first.rev_id).unwrap().assets, []);
    assert_eq!(status(dir.path(), "a.md"), "Working copy: clean");
}

#[test]
fn status_is_modified_while_an_image_is() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.md"), "![a](assets/a.png)\n").unwrap();
    write_asset(dir.path(), "assets/a.png", b"image a");
    new_document(dir.path(), "a.md");

    write_asset(dir.path(), "assets/a.png", b"image b");
    assert_eq!(
        status(dir.path(), "a.md"),
        "Working copy: modified\nAssets: 0 new, 1 modified, 0 de-referenced, 0 missing"
    );
    // A commit would keep the entry of an image that is gone.
    std::fs::remove_file(dir.path().join("assets/a.png")).unwrap();
    assert_eq!(
        status(dir.path(), "a.md"),
        "Working copy: clean\nAssets: 0 new, 0 modified, 0 de-referenced, 1 missing"
    );
    let out = verso(dir.path(), &["commit", "a.md", "-m", "gone"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "no changes\n");
}
