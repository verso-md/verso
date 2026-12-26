//! Integration tests for how `verso status` and `verso comment list` treat the
//! replies in a resolved thread.

use std::path::Path;
use std::process::Command;

/// Run `verso`, which must succeed, and return its stdout.
fn verso(dir: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_verso"))
        .args(args)
        .current_dir(dir)
        .env("VERSO_HOME", dir.join("home"))
        .env("VERSO_AUTHOR_NAME", "Test")
        .env("VERSO_AUTHOR_EMAIL", "test@test.com")
        .env_remove("VERSO_AGENT")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{args:?}: {stderr}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn a_resolved_thread_with_a_reply_is_not_active() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    std::fs::write(dir.join("t.md"), "Hello there.\n").unwrap();
    verso(dir, &["new", "t.md"]);
    let added = verso(dir, &["comment", "t.md", "add", "-l", "1", "Question?"]);
    let id = added.trim().strip_prefix("Comment added: ").unwrap();
    verso(
        dir,
        &["comment", "t.md", "add", "--reply-to", id, "Answer."],
    );

    let status = verso(dir, &["status", "t.md"]);
    assert!(
        status.contains("Comments: 1 active, 0 resolved"),
        "{status}"
    );
    let list = verso(dir, &["comment", "t.md", "list"]);
    assert!(
        list.contains("Question?") && list.contains("Answer."),
        "{list}"
    );

    verso(dir, &["comment", "t.md", "resolve", id]);

    let status = verso(dir, &["status", "t.md"]);
    assert!(
        status.contains("Comments: 0 active, 1 resolved"),
        "{status}"
    );
    let list = verso(dir, &["comment", "t.md", "list"]);
    assert_eq!(list, "No active comments.\n");
    let all = verso(dir, &["comment", "t.md", "list", "--all"]);
    assert!(
        all.contains("Question?") && all.contains("Answer."),
        "{all}"
    );
}
