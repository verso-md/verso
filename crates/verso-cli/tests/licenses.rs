//! Integration tests for `verso licenses`.

use std::process::{Command, Stdio};

fn licenses() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_verso"));
    command.arg("licenses").env(
        "VERSO_HOME",
        std::env::temp_dir().join("verso-licenses-test"),
    );
    command
}

#[test]
fn prints_versos_license_and_the_notices_of_everything_in_the_binary() {
    let out = licenses().output().unwrap();
    assert!(out.status.success(), "{out:?}");
    // Git for Windows checks text files out with CRLF.
    let text = String::from_utf8(out.stdout).unwrap().replace("\r\n", "\n");

    assert!(text.starts_with("MIT License\n"), "{}", &text[..200]);
    for expected in [
        // A crate, C code in one, and what Rust links into every program.
        "\n  serde_json 1.",
        "\nSQLite 3.",
        "\nRust standard library\n",
        "\n  musl 1.",
        // Only in builds for Windows: a crate, and what another one is based on.
        "\n  windows-sys 0.",
        "https://github.com/piscisaureus/wepoll",
        // An npm package, and one that another package contains.
        "\n  svelte 5.",
        "\n  langium 4.",
        // EPL-2.0 asks to say where the source code is.
        "https://github.com/kieler/elkjs/tree/",
        // Code under CC BY-SA, and code that has no license.
        "verso's MIT license doesn't cover it.",
        "https://gist.github.com/mjackson/5311256",
    ] {
        assert!(text.contains(expected), "no {expected:?}");
    }
}

/// The text is longer than a pipe holds, so `head` closes it early.
#[test]
fn stops_quietly_when_the_reader_does() {
    let mut child = licenses()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
}
