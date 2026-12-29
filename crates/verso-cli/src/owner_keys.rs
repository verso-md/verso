//! The owner keys of the documents that were shared from here (protocol §3.6):
//! secrets that let whoever has them delete a document from its server.
//!
//! They are in `~/.verso/owner-keys.jsonl`, which only the user can read, and
//! nowhere else: `.verso.<stem>/`, bundles, logs and errors get passed on. So
//! [`OwnerKey`] can't be printed, and `cli::graphql_post` removes the key it
//! sends from whatever the server answers.
//!
//! A key belongs to a server and a document ID, not to a file. The ID is only
//! known from the server's reply, so a key is first saved with the revision
//! that is about to be shared. If the reply is lost, [`unmatched`] still has the
//! key, and [`document_of`] asks the server which document it is for.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::cli::{graphql_post, same_server_url, validate_doc_id};
use crate::serve::redact_url_userinfo;
use crate::{home, remote_api};

/// One JSON object per line, so that the files of two computers can be joined.
pub(crate) const FILE: &str = "owner-keys.jsonl";
const LOCK_FILE: &str = "owner-keys.lock";

const PREFIX: &str = "verso_owner_";
/// The name in `capabilities.features`.
const FEATURE: &str = "ownerKeys";

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct OwnerKey(String);

impl OwnerKey {
    fn generate() -> Result<Self> {
        let mut bytes = [0u8; 32];
        let random = rustls::crypto::ring::default_provider().secure_random;
        if random.fill(&mut bytes).is_err() {
            bail!("the system gave no random numbers");
        }
        Ok(OwnerKey(format!("{PREFIX}{}", hex::encode(bytes))))
    }

    fn parse(text: &str) -> Option<Self> {
        let digits = text.strip_prefix(PREFIX)?;
        let is_hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
        (digits.len() == 64 && digits.bytes().all(is_hex)).then(|| OwnerKey(text.to_string()))
    }

    /// The secret itself, only to be sent to its server.
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for OwnerKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OwnerKey(hidden)")
    }
}

/// `text` without any owner key, whole or cut short.
pub(crate) fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(PREFIX) {
        out.push_str(&rest[..at]);
        out.push_str("<owner key>");
        rest = rest[at + PREFIX.len()..].trim_start_matches(|c: char| c.is_ascii_hexdigit());
    }
    out + rest
}

/// Whether the variables of a request have an owner key.
pub(crate) fn is_in(variables: &Value) -> bool {
    variables.get("ownerKey").is_some() || variables.pointer("/input/ownerKey").is_some()
}

// ---------------------------------------------------------------------------
// The file
// ---------------------------------------------------------------------------

/// A key whose document isn't known: the server's reply is still to come, or
/// was lost.
pub(crate) struct Unmatched {
    pub(crate) key: OwnerKey,
    /// The revision that was shared.
    pub(crate) initial_head: String,
}

/// Where the keys are, for people to read.
pub(crate) fn display_path() -> String {
    home::state_display(FILE)
}

/// Make a key for a document about to be created on the server `url` with the
/// revision `initial_head`, and save it.
pub(crate) fn create(url: &str, initial_head: &str) -> Result<OwnerKey> {
    let key = OwnerKey::generate()?;
    let line = json!({
        "key": key.expose(),
        // A password in the URL has no use here.
        "url": redact_url_userinfo(url),
        "doc_id": null,
        "initial_head": initial_head,
        "created_at": crate::time::now_iso8601(),
    });
    edit(|lines| lines.push(line.to_string()))?;
    Ok(key)
}

/// Save that `key` is for the document `doc_id`.
pub(crate) fn set_document(key: &OwnerKey, doc_id: &str) -> Result<()> {
    edit(|lines| {
        for line in lines {
            if let Some(mut value) = value_with(line, key) {
                value["doc_id"] = doc_id.into();
                *line = value.to_string();
            }
        }
    })
}

/// Delete `key`, whose document is gone.
pub(crate) fn forget(key: &OwnerKey) -> Result<()> {
    edit(|lines| lines.retain(|line| value_with(line, key).is_none()))
}

/// The key of the document `doc_id` on the server `url`, if it is here.
pub(crate) fn find(url: &str, doc_id: &str) -> Result<Option<OwnerKey>> {
    let entries = read()?;
    let found = entries.into_iter().find(|(key_url, entry)| {
        entry["doc_id"] == doc_id && same_server_url(key_url, &redact_url_userinfo(url))
    });
    Ok(found.and_then(|(_, entry)| key_of(&entry)))
}

/// The keys for the server `url` whose documents aren't known.
pub(crate) fn unmatched(url: &str) -> Result<Vec<Unmatched>> {
    let entries = read()?;
    let is_known = |key: &OwnerKey| {
        let mut entries = entries.iter();
        entries.any(|(_, e)| e["doc_id"].is_string() && key_of(e).as_ref() == Some(key))
    };
    let mut found = Vec::new();
    for (key_url, entry) in &entries {
        let Some(key) = key_of(entry).filter(|key| !is_known(key)) else {
            continue;
        };
        if let Some(head) = entry["initial_head"].as_str() {
            if same_server_url(key_url, &redact_url_userinfo(url)) {
                found.push(Unmatched {
                    key,
                    initial_head: head.to_string(),
                });
            }
        }
    }
    Ok(found)
}

fn key_of(entry: &Value) -> Option<OwnerKey> {
    OwnerKey::parse(entry["key"].as_str()?)
}

fn value_with(line: &str, key: &OwnerKey) -> Option<Value> {
    let value: Value = serde_json::from_str(line).ok()?;
    (key_of(&value).as_ref() == Some(key)).then_some(value)
}

/// Every entry with its server's URL. Lines that can't be read are skipped.
fn read() -> Result<Vec<(String, Value)>> {
    let Some(dir) = home::verso_home_dir() else {
        return Ok(Vec::new());
    };
    let text = read_file(&dir.join(FILE))?;
    let parse = |line: &str| {
        let value: Value = serde_json::from_str(line).ok()?;
        Some((value["url"].as_str()?.to_string(), value))
    };
    Ok(text.lines().filter_map(parse).collect())
}

/// Never shows what is in the file, not even in an error.
fn read_file(path: &Path) -> Result<String> {
    // It may have been copied here from another computer.
    #[cfg(unix)]
    if let Ok(meta) = std::fs::metadata(path) {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            let _ = std::fs::set_permissions(path, PermissionsExt::from_mode(0o600));
        }
    }
    match std::fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        result => result.with_context(|| format!("failed to read {}", display_path())),
    }
}

/// Change the lines of the file. What isn't changed is kept as it is, also
/// lines that this version of verso can't read.
fn edit(change: impl FnOnce(&mut Vec<String>)) -> Result<()> {
    let dir = home::verso_home_dir()
        .context("there is no home directory for it (set HOME or VERSO_HOME)")?;
    write_in(&dir, change).with_context(|| format!("failed to write {}", display_path()))
}

fn write_in(dir: &Path, change: impl FnOnce(&mut Vec<String>)) -> Result<()> {
    home::create_state_dir(dir)?;
    let _lock = verso_core::store::lock_file(&dir.join(LOCK_FILE))?;
    let path = dir.join(FILE);
    let mut lines: Vec<String> = read_file(&path)?.lines().map(String::from).collect();
    change(&mut lines);
    let mut text = lines.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    // A link to the file stays one.
    let path = path.canonicalize().unwrap_or(path);
    let parent: PathBuf = path.parent().unwrap_or(dir).to_path_buf();
    // Only the user can read a temporary file. The file is replaced as a whole,
    // so a crash can't cost the keys that were in it.
    let mut file = tempfile::Builder::new()
        .prefix(".owner-keys-")
        .tempfile_in(&parent)?;
    file.write_all(text.as_bytes())?;
    home::give_to_owner_of(dir, file.as_file());
    file.as_file().sync_all()?;
    file.persist(&path)?;
    // For the new name to last through a power cut too.
    #[cfg(unix)]
    let _ = std::fs::File::open(&parent).and_then(|dir| dir.sync_all());
    Ok(())
}

// ---------------------------------------------------------------------------
// Asking the server
// ---------------------------------------------------------------------------

/// Whether the server at `graphql_url` has owner keys. An error if it can't be
/// told: the document would never get a key if that counted as no.
pub(crate) async fn is_supported(graphql_url: &str) -> Result<bool> {
    let answer = graphql_post(graphql_url, remote_api::GET_FEATURES, json!({})).await;
    let data = match answer {
        // As from any server that doesn't know the field.
        Err(e) if format!("{e:#}").contains("capabilities") => return Ok(false),
        answer => answer.context("could not ask the server whether it has owner keys")?,
    };
    let features = data.pointer("/capabilities/features");
    let features = features.and_then(Value::as_array);
    Ok(features.is_some_and(|names| names.iter().any(|name| name == FEATURE)))
}

/// The ID of the document that was created with `key`, if there is one.
pub(crate) async fn document_of(graphql_url: &str, key: &OwnerKey) -> Result<Option<String>> {
    let variables = json!({ "ownerKey": key.expose() });
    let data = graphql_post(
        graphql_url,
        remote_api::GET_DOCUMENT_BY_OWNER_KEY,
        variables,
    )
    .await?;
    let Some(id) = data.pointer("/documentByOwnerKey/id") else {
        // Null, not missing: that would be no answer.
        return match data.get("documentByOwnerKey") {
            Some(Value::Null) => Ok(None),
            _ => bail!("missing documentByOwnerKey in response"),
        };
    };
    let id = id.as_str().context("missing id in response")?;
    validate_doc_id(id)?;
    Ok(Some(id.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path() -> PathBuf {
        home::verso_home_dir().unwrap().join(FILE)
    }

    /// One test, as unit tests can share the state directory.
    #[test]
    fn test_keys_are_found_by_server_and_document() {
        const URL: &str = "https://me:password@keys.example/";
        let key = create(URL, "head1").unwrap();
        assert!(find(URL, "doc1").unwrap().is_none());
        let waiting = unmatched("https://keys.example").unwrap();
        assert_eq!(waiting.len(), 1);
        assert!(waiting[0].key == key && waiting[0].initial_head == "head1");
        assert!(unmatched("https://other.example").unwrap().is_empty());

        set_document(&key, "doc1").unwrap();
        assert!(find("https://KEYS.example", "doc1").unwrap() == Some(key.clone()));
        assert!(find("https://keys.example", "doc2").unwrap().is_none());
        assert!(find("http://keys.example", "doc1").unwrap().is_none());
        assert!(unmatched(URL).unwrap().is_empty());
        assert!(!std::fs::read_to_string(path())
            .unwrap()
            .contains("password"));

        // Joined with the file of another computer, from before the reply, and
        // with a line from a newer verso.
        let text = std::fs::read_to_string(path()).unwrap();
        let early = text.replace("\"doc1\"", "null");
        std::fs::write(path(), format!("{early}{text}{{\"new\":1}}\nnot JSON")).unwrap();
        assert!(unmatched(URL).unwrap().is_empty());
        let other = create(URL, "head2").unwrap();
        assert!(other != key);
        forget(&key).unwrap();
        assert!(find(URL, "doc1").unwrap().is_none());
        let text = std::fs::read_to_string(path()).unwrap();
        assert!(text.contains("{\"new\":1}\nnot JSON\n"), "{text}");
        forget(&other).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_only_the_user_can_read_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join(FILE);
        let mode = || std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        write_in(tmp.path(), |lines| lines.push("{}".into())).unwrap();
        assert_eq!(mode(), 0o600);
        std::fs::set_permissions(&file, PermissionsExt::from_mode(0o644)).unwrap();
        read_file(&file).unwrap();
        assert_eq!(mode(), 0o600);

        // A link to a file elsewhere stays one.
        let real = tmp.path().join("real");
        std::fs::rename(&file, &real).unwrap();
        std::os::unix::fs::symlink(&real, &file).unwrap();
        write_in(tmp.path(), |lines| lines.push("{}".into())).unwrap();
        assert!(file.is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "{}\n{}\n");
    }

    #[test]
    fn test_a_key_is_never_shown() {
        let key = OwnerKey::generate().unwrap();
        assert!(OwnerKey::parse(key.expose()) == Some(key.clone()));
        assert!(OwnerKey::parse(&key.expose().to_uppercase()).is_none());
        assert!(OwnerKey::parse(&key.expose()[1..]).is_none());
        assert_eq!(format!("{key:?}"), "OwnerKey(hidden)");
        let text = format!("bad \"{}\", or {}", key.expose(), &key.expose()[..30]);
        assert_eq!(redact(&text), "bad \"<owner key>\", or <owner key>");
        assert_eq!(redact("nothing"), "nothing");
    }
}
