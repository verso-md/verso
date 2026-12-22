//! End-to-end tests of `verso read` (CLI reference §4).

use serde_json::Value;
use std::process::{Command, Output};

const TEXT: &str = "# Café\n\n- one\n  - two\n\n```\nlet x;\n```\n";

struct Env {
    tmp: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let env = Env {
            tmp: tempfile::tempdir().unwrap(),
        };
        env.write(TEXT);
        env.run(&["new", "doc.md"]);
        env
    }

    /// Run a command that must succeed.
    fn run(&self, args: &[&str]) -> Output {
        let out = Command::new(env!("CARGO_BIN_EXE_verso"))
            .args(args)
            .current_dir(self.tmp.path())
            .env("VERSO_HOME", self.tmp.path().join("home"))
            .env("VERSO_AUTHOR_NAME", "Alice")
            .env("VERSO_AUTHOR_EMAIL", "alice@example.com")
            .env_remove("VERSO_AGENT")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        out
    }

    fn write(&self, text: &str) {
        std::fs::write(self.tmp.path().join("doc.md"), text).unwrap();
    }
}

#[test]
fn prints_the_file_byte_for_byte() {
    let env = Env::new();
    let out = env.run(&["read"]);
    assert_eq!(out.stdout, TEXT.as_bytes());
    assert!(out.stderr.is_empty());

    // Even what a commit would normalize.
    let raw = "\u{feff}a \r\n\r\n\r\n\r\n\r\nb";
    env.write(raw);
    let out = env.run(&["read", "doc.md"]);
    assert_eq!(out.stdout, raw.as_bytes());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.starts_with("note: ") && stderr.contains("uncommitted changes"),
        "{stderr}"
    );
    assert!(env.run(&["--quiet", "read"]).stderr.is_empty());
}

#[test]
fn json_and_text_give_the_same_tokens() {
    let env = Env::new();
    let args = ["read", "--json", "--max-block-chars", "3"];
    let json: Value = serde_json::from_slice(&env.run(&args).stdout).unwrap();
    assert_eq!(json["head"].as_str().unwrap().len(), 64);
    assert_eq!(json["modified"], false);
    assert_eq!(json["total_blocks"], 4);
    let blocks = json["blocks"].as_array().unwrap();
    let token = |i: usize| blocks[i]["token"].as_str().unwrap();
    let code = serde_json::json!({
        "index": 3, "token": token(3), "kind": "code",
        "start_line": 7, "end_line": 7, "text": "let", "cut": true,
    });
    assert_eq!(blocks[3], code);

    let text = String::from_utf8(env.run(&["read", "--anchors"]).stdout).unwrap();
    let expected = format!(
        "[{}]\n# Café\n\n[{}]\n- one\n[{}]\n  - two\n\n[{}]\n```\nlet x;\n```\n",
        token(0),
        token(1),
        token(2),
        token(3)
    );
    assert_eq!(text, expected);

    let args = ["read", "--grep", "O", "--offset", "1", "--limit", "5"];
    assert_eq!(env.run(&args).stdout, b"  - two\n");
}
