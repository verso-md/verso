//! The error codes of a sync server that the CLI acts on (protocol §3.4).
//!
//! Read a code only with [`ErrorCode::of`] and [`ErrorCode::is_present`]: the
//! tests check that every code here is in the spec, and that no other file
//! reads `extensions.code`.

use serde_json::Value;

/// Defines the codes in one list, so that the tests can't miss one.
macro_rules! error_codes {
    ($($variant:ident => $code:literal),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum ErrorCode {
            $($variant),+
        }

        impl ErrorCode {
            #[cfg(test)]
            const ALL: &[(ErrorCode, &str)] = &[$((ErrorCode::$variant, $code)),+];

            fn parse(code: &str) -> Option<ErrorCode> {
                match code {
                    $($code => Some(ErrorCode::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

error_codes! {
    DocumentFull => "DOCUMENT_FULL",
    StorageFull => "STORAGE_FULL",
    RateLimited => "RATE_LIMITED",
    PullTooLarge => "PULL_TOO_LARGE",
    PushTooLarge => "PUSH_TOO_LARGE",
    Conflict => "CONFLICT",
    DocumentDeleted => "DOCUMENT_DELETED",
    OwnerKeyRejected => "OWNER_KEY_REJECTED",
    OwnerKeyInUse => "OWNER_KEY_IN_USE",
}

impl ErrorCode {
    /// The code of one entry of a response's `errors`. `None` if it has none
    /// or the CLI doesn't know it: both are ordinary errors.
    pub(crate) fn of(error: &Value) -> Option<ErrorCode> {
        Self::parse(error.pointer("/extensions/code")?.as_str()?)
    }

    /// Whether an entry of `errors` has a code at all, known to the CLI or not.
    pub(crate) fn is_present(error: &Value) -> bool {
        error
            .pointer("/extensions/code")
            .is_some_and(|code| !code.is_null())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    /// The codes in the table of the spec's "Error Codes" section.
    fn spec_codes() -> Vec<String> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/verso-protocol.md");
        let spec = std::fs::read_to_string(path).unwrap();
        spec.lines()
            .skip_while(|l| *l != "## 3.4 Error Codes")
            .skip(1)
            .take_while(|l| !l.starts_with('#'))
            .filter_map(|l| l.strip_prefix("| `")?.split_once('`'))
            .map(|(code, _)| code.to_string())
            .collect()
    }

    fn rust_files(dir: &Path, files: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_files(&path, files);
            } else if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
    }

    #[test]
    fn test_every_code_is_in_the_spec() {
        let spec = spec_codes();
        for (_, code) in ErrorCode::ALL {
            assert!(
                spec.iter().any(|c| c == code),
                "{code} is not in spec/verso-protocol.md, section 3.4 (found {spec:?})"
            );
        }
    }

    /// Reading a code anywhere else would bypass the test above. This is a
    /// text search, so it finds only the usual ways to do that.
    #[test]
    fn test_codes_are_read_only_here() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_files(&src, &mut files);
        assert!(files.contains(&src.join("cli.rs")));
        files.retain(|f| *f != src.join("error_code.rs"));
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            for access in [
                "/extensions/code",
                "\"/extensions\"",
                "[\"extensions\"]",
                "get(\"extensions\")",
            ] {
                assert!(
                    !text.contains(access),
                    "{} may read an error code (`{access}`); use ErrorCode::of",
                    file.display()
                );
            }
        }
    }

    #[test]
    fn test_of() {
        let error = |code: Value| serde_json::json!({ "extensions": { "code": code } });
        for (variant, code) in ErrorCode::ALL {
            assert_eq!(ErrorCode::of(&error((*code).into())), Some(*variant));
        }
        assert_eq!(ErrorCode::of(&error("SOMETHING_NEW".into())), None);
        assert_eq!(ErrorCode::of(&error(42.into())), None);
        assert_eq!(ErrorCode::of(&serde_json::json!({ "message": "x" })), None);

        assert!(ErrorCode::is_present(&error("CONFLICT".into())));
        assert!(ErrorCode::is_present(&error("SOMETHING_NEW".into())));
        assert!(!ErrorCode::is_present(&error(Value::Null)));
        assert!(!ErrorCode::is_present(
            &serde_json::json!({ "message": "x" })
        ));
    }
}
