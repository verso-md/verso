//! A `.verso` bundle written by an older build must keep unpacking.
//!
//! `fixtures/demo-pre-613.verso` is `examples/demo` packed by the CLI as it
//! was before the dependency bumps to zstd 0.14 and sha2 0.11 (from zstd 0.13, sha2 0.10). It
//! guards the bundle format (spec format 1.1) against compression or hashing
//! changes in future dependency upgrades.

use std::process::Command;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/demo-pre-613.verso"
);

const REVISIONS: [&str; 3] = [
    "a26ad85f1439a2477f20509ee247801d6876b06df722762f308ae4e2eafb5c79",
    "cf0b59142c8788171c767f5cc01076e69fd364a8e9c5c5baf3bc78d309509777",
    "88b822e4bb71bc63cdf1d980b43e4083d983f34a0f4276e846e03b65fd8e40bf",
];

fn verso(dir: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_verso"))
        .args(args)
        .current_dir(dir)
        .env("VERSO_HOME", dir.join("verso-home"))
        .env("VERSO_AUTHOR_NAME", "Test")
        .env_remove("VERSO_AGENT")
        .env("VERSO_AUTHOR_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "verso {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn pre_613_bundle_unpacks_with_identical_revision_ids() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::copy(FIXTURE, dir.join("demo.verso")).unwrap();

    verso(dir, &["unpack", "demo.verso"]);

    // validate recomputes every revision ID from its stored content.
    verso(dir, &["validate", "demo.md"]);

    let head = std::fs::read_to_string(dir.join(".verso.demo/HEAD")).unwrap();
    assert_eq!(head.trim(), REVISIONS[0]);

    let log = verso(dir, &["log", "--oneline", "demo.md"]);
    let ids: Vec<&str> = log
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    let expected: Vec<&str> = REVISIONS.iter().map(|id| &id[..12]).collect();
    assert_eq!(ids, expected);
}
