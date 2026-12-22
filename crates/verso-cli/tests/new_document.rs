//! Integration tests for what `verso new` says and does when the Markdown
//! file does or doesn't exist yet.

use std::path::Path;
use std::process::{Command, Output};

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

/// The content recorded in the document's HEAD revision.
fn head_content(md: &Path) -> Vec<u8> {
    let store = Store::open_for_file(md).unwrap();
    let head = store.read_head().unwrap().unwrap();
    let rev = store.read_revision(&head).unwrap();
    assert!(rev.parents.is_empty());
    store.read_object(&rev.content_hash).unwrap()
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

/// A dangling link has no text to adopt: its target is created, so the
/// message must not claim an existing file was kept.
#[cfg(unix)]
#[test]
fn dangling_symlink_says_created() {
    let dir = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("target.md", dir.path().join("a.md")).unwrap();

    let stdout = new_document(dir.path(), "a.md");
    assert!(stdout.starts_with("Created a.md: "), "{stdout}");
    assert!(dir.path().join("target.md").exists());
}
