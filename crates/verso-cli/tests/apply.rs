//! End-to-end tests of `verso apply` (CLI reference §4).

use serde_json::Value;
use std::io::Write as _;
use std::process::{Command, Output, Stdio};

const TEXT: &str = "# Plan\n\nGrew 40%.\n\n- one\n- two\n";
const EDITS: &str = r#"[
  { "exact": "40%", "replacement": "38%" },
  { "exact": "- one", "replacement": "" }
]"#;
const EDITED: &str = "# Plan\n\nGrew 38%.\n\n- two\n";

struct Env {
    tmp: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let env = Env {
            tmp: tempfile::tempdir().unwrap(),
        };
        std::fs::write(env.tmp.path().join("doc.md"), TEXT).unwrap();
        env.run(&["new", "doc.md"], "");
        env
    }

    fn output(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_verso"))
            .args(args)
            .current_dir(self.tmp.path())
            .env("VERSO_HOME", self.tmp.path().join("home"))
            .env("VERSO_AUTHOR_NAME", "Alice")
            .env("VERSO_AUTHOR_EMAIL", "alice@example.com")
            .env_remove("VERSO_AGENT")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that fails early may not read it.
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        child.wait_with_output().unwrap()
    }

    /// The stdout of a command that must succeed.
    fn run(&self, args: &[&str], stdin: &str) -> String {
        let out = self.output(args, stdin);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    /// The stderr of a command that must fail with `code`.
    fn fail(&self, args: &[&str], stdin: &str, code: i32) -> String {
        let out = self.output(args, stdin);
        assert_eq!(out.status.code(), Some(code), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        String::from_utf8(out.stderr).unwrap()
    }

    fn text(&self) -> String {
        std::fs::read_to_string(self.tmp.path().join("doc.md")).unwrap()
    }
}

#[test]
fn applies_edits_from_a_file_or_stdin() {
    let env = Env::new();
    std::fs::write(env.tmp.path().join("edits.json"), EDITS).unwrap();
    let out = env.run(&["apply", "edits.json", "-m", "Fix"], "");
    assert!(
        out.starts_with('[') && out.ends_with("] Fix (as Alice <alice@example.com>)\n"),
        "{out}"
    );
    assert_eq!(env.text(), EDITED);
    assert_eq!(env.run(&["log", "--oneline"], "").lines().count(), 2);

    let more = r#"[{ "exact": "two", "replacement": "2" }]"#;
    let out = env.run(&["apply", "doc.md", "-", "--json"], more);
    let json: Value = serde_json::from_str(&out).unwrap();
    let expected = serde_json::json!({
        "committed": true,
        "rev_id": json["rev_id"],
        "edits": [{ "start_line": 5, "end_line": 5 }],
        "anchor_changes": [],
    });
    assert_eq!(json, expected);
    let shown = env.run(&["show", json["rev_id"].as_str().unwrap()], "");
    assert!(shown.contains("- 2"), "{shown}");
}

#[test]
fn a_dry_run_prints_the_diff_that_is_committed() {
    let env = Env::new();
    let dry = env.run(&["apply", "-", "--dry-run"], EDITS);
    assert_eq!(env.text(), TEXT);
    let json = env.run(&["apply", "-", "--dry-run", "--json"], EDITS);
    let json: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json["committed"], false);
    assert_eq!(json["diff"], dry.as_str());

    let old = json["rev_id"].as_str().unwrap();
    env.run(&["apply", "-", "--base", old], EDITS);
    let committed = env.run(&["diff", "doc.md", old], "");
    let hunks = |diff: &str| diff[diff.find("@@").unwrap()..].to_string();
    assert_eq!(hunks(&dry), hunks(&committed));

    let stderr = env.fail(&["apply", "-", "--base", old], "[]", 1);
    assert!(stderr.contains("HEAD is no longer"), "{stderr}");
}

/// The dry run says so before the change is made.
#[test]
fn lists_the_comments_that_an_edit_orphans() {
    let env = Env::new();
    let added = env.run(&["comment", "add", "Source?", "--quote", "Grew"], "");
    let id = added.trim().rsplit(' ').next().unwrap();
    let edits = r#"[{ "exact": "Grew 40%.", "replacement": "The release date is not set." }]"#;
    let run = |args: &[&str]| {
        let out = env.output(args, edits);
        assert!(out.status.success(), "{out:?}");
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        (json, String::from_utf8(out.stderr).unwrap())
    };

    let (dry, warning) = run(&["apply", "-", "--dry-run", "--json"]);
    let expected = serde_json::json!([{
        "id": id,
        "type": "comment",
        "old_state": "attached",
        "new_state": "orphaned",
        "exact": "Grew",
    }]);
    assert_eq!(dry["anchor_changes"], expected);
    let named = format!("  comment {id} on \"Grew\"\n");
    assert!(
        warning.contains("1 anchor(s) would be ORPHANED"),
        "{warning}"
    );
    assert!(warning.contains(&named), "{warning}");
    let listed = env.run(&["comment", "list"], "");
    assert!(!listed.contains("[ORPHANED]"), "{listed}");

    let (real, warning) = run(&["apply", "-", "--json"]);
    assert_eq!(real["anchor_changes"], expected);
    assert!(warning.contains("1 anchor(s) are ORPHANED"), "{warning}");
    assert!(warning.contains(&named), "{warning}");
}

#[test]
fn commit_and_suggest_apply_name_what_they_orphan() {
    for quiet in [false, true] {
        let env = Env::new();
        env.run(&["comment", "add", "Source?", "--quote", "Grew"], "");
        let suggest = ["suggest", "create", "--quote", "Grew 40%.", "Nothing yet."];
        env.run(&suggest, "");
        let listed = env.run(&["suggest", "list"], "");
        let id = listed.split_whitespace().next().unwrap();
        for args in [vec!["suggest", "apply", id], vec!["commit", "-m", "Edit"]] {
            let args = [if quiet { vec!["--quiet"] } else { vec![] }, args].concat();
            let out = env.output(&args, "");
            assert!(out.status.success(), "{out:?}");
            let stderr = String::from_utf8(out.stderr).unwrap();
            assert_eq!(stderr.contains("on \"Grew\""), !quiet, "{stderr}");
        }
    }
}

#[test]
fn bad_input_changes_nothing() {
    let env = Env::new();
    let stderr = env.fail(&["apply", "doc.md"], EDITS, 2);
    assert!(stderr.contains("JSON file with the edits"), "{stderr}");
    for input in [
        "",
        "{}",
        r#"[{ "exact": "one" }]"#,
        r#"[{ "exact": "one", "replacement": "1", "ocurrence": 1 }]"#,
    ] {
        let stderr = env.fail(&["apply", "-"], input, 1);
        assert!(stderr.contains("invalid edits in stdin"), "{stderr}");
    }
    let missing = EDITS.replace("- one", "- three");
    let stderr = env.fail(&["apply", "-", "--json"], &missing, 1);
    assert!(stderr.contains("1 of 2 edits"), "{stderr}");
    assert!(stderr.contains("edits[1]: quoted text"), "{stderr}");
    assert_eq!(env.text(), TEXT);
}
