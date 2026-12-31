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
use std::collections::HashSet;
use std::io::Write as _;
use std::path::Path;
use verso_core::store::Store;

use crate::cli::{
    graphql_post, same_server_url, url_without_userinfo, validate_doc_id, warn_once, ServerError,
};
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

/// `text` without any owner key, whole or cut short, and without any longer
/// part of `key` on its own.
pub(crate) fn redact(text: &str, key: &str) -> String {
    hide_digits(&hide_prefixed(text), key.trim_start_matches(PREFIX))
}

/// Take `key` out of the server's `answer`. In `errors`, that is all that
/// [`redact`] does. Data can have an ID that only starts like a key, and is
/// needed as it is.
pub(crate) fn redact_answer(answer: &mut Value, key: &str) {
    let digits = key.trim_start_matches(PREFIX);
    let Some(fields) = answer.as_object_mut() else {
        return change_strings(answer, &|text| redact(text, key));
    };
    for (name, value) in fields {
        match name.as_str() {
            "data" => change_strings(value, &|text| hide_digits(text, digits)),
            _ => change_strings(value, &|text| redact(text, key)),
        }
    }
}

fn change_strings(value: &mut Value, change: &impl Fn(&str) -> String) {
    match value {
        Value::String(text) => *text = change(text),
        Value::Array(items) => items.iter_mut().for_each(|v| change_strings(v, change)),
        Value::Object(fields) => fields.values_mut().for_each(|v| change_strings(v, change)),
        _ => {}
    }
}

fn hide_prefixed(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(PREFIX) {
        out.push_str(&rest[..at]);
        out.push_str("<owner key>");
        rest = rest[at + PREFIX.len()..].trim_start_matches(|c: char| c.is_ascii_hexdigit());
    }
    out + rest
}

fn hide_digits(text: &str, digits: &str) -> String {
    /// So many digits in a row are the same only if they are from the key.
    const PART: usize = 12;
    let is_part = |run: &str| {
        let run = run.to_ascii_lowercase();
        let mut parts = run.as_bytes().windows(PART);
        parts.any(|part| digits.as_bytes().windows(PART).any(|d| d == part))
    };
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(|c: char| c.is_ascii_hexdigit()) {
        let (before, run) = rest.split_at(at);
        let end = run.find(|c: char| !c.is_ascii_hexdigit());
        let (run, after) = run.split_at(end.unwrap_or(run.len()));
        out.push_str(before);
        out.push_str(if is_part(run) { "<owner key>" } else { run });
        rest = after;
    }
    out + rest
}

/// The owner key in the variables of a request, if they have one.
pub(crate) fn in_variables(variables: &Value) -> Option<&str> {
    let key = variables.get("ownerKey");
    key.or_else(|| variables.pointer("/input/ownerKey"))?
        .as_str()
}

// ---------------------------------------------------------------------------
// The file
// ---------------------------------------------------------------------------

/// A key and what is saved with it.
pub(crate) struct Saved {
    pub(crate) key: OwnerKey,
    /// The server it is for.
    pub(crate) url: String,
    /// The document's ID, once it is known.
    pub(crate) doc_id: Option<String>,
    /// See [`note_deleting`].
    pub(crate) deleting: Option<String>,
    /// The revision that was shared.
    pub(crate) initial_head: Option<String>,
    /// The name of the file that was shared.
    pub(crate) name: Option<String>,
    /// When it was shared.
    pub(crate) created_at: Option<String>,
    /// The ID that this machine's index gives the local copy that was shared.
    pub(crate) local_id: Option<String>,
    /// The [`copy_id`] of its files.
    copy: Option<String>,
}

/// The local copy of a document that is shared.
pub(crate) struct Copy<'a> {
    pub(crate) store: &'a Store,
    /// Its file name, for the user to recognize it by.
    pub(crate) name: &'a str,
    /// Its ID in the index, which belongs to its path. `None` if the index can't
    /// be used.
    pub(crate) local_id: Option<&'a str>,
}

impl Copy<'_> {
    /// Whether `saved` was made for this copy, at the same path and with the same
    /// files. False if that can't be told.
    pub(crate) fn is_of(&self, saved: &Saved) -> bool {
        let Some(initial_head) = saved.initial_head.as_deref() else {
            return false;
        };
        let files = copy_id(self.store, initial_head);
        self.local_id.is_some()
            && self.local_id == saved.local_id.as_deref()
            && files.is_some()
            && files == saved.copy
    }
}

/// What tells the files of `store` from those of a copy, also of one that is
/// moved to the same path later. That is where the file system has the store and
/// the revision `rev`, which is never written again, and when it last changed
/// that revision's entry. A program that copies files can't choose any of these.
fn copy_id(store: &Store, rev: &str) -> Option<String> {
    let dir = std::fs::metadata(store.verso_dir()).ok()?;
    let file = std::fs::metadata(store.verso_dir().join("objects").join(rev)).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (dir, ino, at, ns) = (dir.ino(), file.ino(), file.ctime(), file.ctime_nsec());
        Some(format!("{dir}-{ino}-{at}.{ns:09}"))
    }
    #[cfg(not(unix))]
    {
        let created = |meta: &std::fs::Metadata| {
            let since = meta.created().ok()?.duration_since(std::time::UNIX_EPOCH);
            Some(since.ok()?.as_nanos())
        };
        Some(format!("{}-{}", created(&dir)?, created(&file)?))
    }
}

impl Saved {
    pub(crate) fn of(entry: &Value) -> Option<Self> {
        let text = |field: &str| entry[field].as_str().map(String::from);
        Some(Saved {
            key: key_of(entry)?,
            url: text("url").unwrap_or_default(),
            doc_id: text("doc_id"),
            deleting: text("deleting"),
            initial_head: text("initial_head"),
            name: text("name"),
            created_at: text("created_at"),
            local_id: text("local_id"),
            copy: text("copy"),
        })
    }
}

/// Where the keys are, for people to read.
pub(crate) fn display_path() -> String {
    home::state_display(FILE)
}

/// Make a key for a document about to be created on the server `url` with the
/// revision `initial_head`, and save it. Until the document's ID is known, what is
/// saved about `copy` says which local copy the key is for.
pub(crate) fn create(url: &str, initial_head: &str, copy: &Copy) -> Result<OwnerKey> {
    // A password in the URL has no use here.
    let url = url_without_userinfo(url).context("the server's URL is not valid")?;
    let key = OwnerKey::generate()?;
    let line = json!({
        "key": key.expose(),
        "url": url,
        "doc_id": null,
        "initial_head": initial_head,
        "name": copy.name,
        "local_id": copy.local_id,
        "copy": copy_id(copy.store, initial_head),
        "created_at": crate::time::now_iso8601(),
    });
    edit(|lines| lines.push(line.to_string()))?;
    Ok(key)
}

/// Save that `key` is for the document `doc_id`.
pub(crate) fn set_document(key: &OwnerKey, doc_id: &str) -> Result<()> {
    set(key, "doc_id", doc_id.into())
}

/// Save that the document `doc_id` of `key`, whose reply was lost, is about to be
/// deleted. If that reply is lost too, the server no longer says which document it
/// was. Not as its `doc_id`: `verso share` still has to ask for the document, which
/// is there if the deletion failed.
pub(crate) fn note_deleting(key: &OwnerKey, doc_id: &str) -> Result<()> {
    set(key, "deleting", doc_id.into())
}

/// Save that the server says the document of `key` was deleted. The key stays:
/// a server that is wrong about that, or restored from a backup, must not cost
/// the user their only way to delete the document.
pub(crate) fn note_deleted(key: &OwnerKey) -> Result<()> {
    set(key, "deleted_at", crate::time::now_iso8601().into())
}

fn set(key: &OwnerKey, field: &str, to: Value) -> Result<()> {
    edit(|lines| {
        for line in lines {
            if let Some(mut value) = value_with(line, key) {
                value[field] = to.clone();
                *line = value.to_string();
            }
        }
    })
}

/// The key of the document `doc_id` on the server `url`, if it is here.
pub(crate) fn find(url: &str, doc_id: &str) -> Result<Option<Saved>> {
    let entries = read()?;
    let mut of_document = entries.iter().filter(|(key_url, entry)| {
        let is_it = entry["doc_id"] == doc_id || entry["deleting"] == doc_id;
        is_it && same_server_url(key_url, url)
    });
    Ok(of_document.find_map(|(_, entry)| Saved::of(entry)))
}

/// The keys for the server `url` whose documents aren't known: the reply is
/// still to come, or was lost. Not those whose document was deleted.
pub(crate) fn unmatched(url: &str) -> Result<Vec<Saved>> {
    without(Some(url), &["doc_id", "deleted_at"])
}

/// [`unmatched`], and those whose document the server said was deleted. It can be
/// wrong about that, and the key is still the only way to delete the document.
pub(crate) fn unmatched_or_deleted(url: &str) -> Result<Vec<Saved>> {
    without(Some(url), &["doc_id"])
}

/// The keys for any server, except those whose document was deleted.
pub(crate) fn not_deleted() -> Result<Vec<Saved>> {
    without(None, &["deleted_at"])
}

/// Every key, in the order they were made.
pub(crate) fn all() -> Result<Vec<Saved>> {
    without(None, &[])
}

/// The keys for the server `url`, or for any, that have none of `fields`.
fn without(url: Option<&str>, fields: &[&str]) -> Result<Vec<Saved>> {
    let entries = read()?;
    // Another line can have the same key, if two files were joined.
    let settled = entries
        .iter()
        .filter(|(_, entry)| fields.iter().any(|field| entry[*field].is_string()));
    let settled: HashSet<&str> = settled.filter_map(|(_, e)| e["key"].as_str()).collect();
    let of_server = entries
        .iter()
        .filter(|(key_url, _)| url.is_none_or(|url| same_server_url(key_url, url)));
    let saved = of_server.filter_map(|(_, entry)| Saved::of(entry));
    Ok(saved
        .filter(|saved| !settled.contains(saved.key.expose()))
        .collect())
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
    let file = match std::fs::File::open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        file => file,
    };
    let read = |file: std::fs::File| -> Result<String> {
        #[cfg(unix)]
        {
            check_owner(path, &file)?;
            keep_private(path, &file)?;
        }
        Ok(std::io::read_to_string(file)?)
    };
    file.map_err(Into::into)
        .and_then(read)
        .with_context(|| format!("failed to read {}", display_path()))
}

/// Refuse a `file` that belongs to somebody else than the directory of `path`,
/// where it was opened. If root runs this in a user's directory, a link there
/// could lead to a file that the user may not read, whose lines would then be
/// copied to theirs. Checks what was opened, so it can't be exchanged after.
#[cfg(unix)]
fn check_owner(path: &Path, file: &std::fs::File) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let dir = path.parent().context("it has no directory")?;
    let owner = file.metadata()?.uid();
    if owner == std::fs::metadata(dir)?.uid() || (owner != 0 && owner == my_uid(dir)?) {
        return Ok(());
    }
    bail!("it belongs to another user than the directory it is in")
}

/// The user this runs as, as the owner of a new file in `dir`.
#[cfg(unix)]
fn my_uid(dir: &Path) -> std::io::Result<u32> {
    use std::os::unix::fs::MetadataExt;
    Ok(tempfile::tempfile_in(dir)?.metadata()?.uid())
}

/// Let only the user read `file`, opened at `path`: it may have been copied here
/// from another computer.
#[cfg(unix)]
fn keep_private(path: &Path, file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let is_open = |meta: &std::fs::Metadata| meta.permissions().mode() & 0o077 != 0;
    let meta = file.metadata()?;
    if !is_open(&meta) {
        return Ok(());
    }
    // Not through a link, which could lead root to any file.
    let entry = std::fs::symlink_metadata(path)?;
    if (entry.dev(), entry.ino()) == (meta.dev(), meta.ino()) {
        let _ = file.set_permissions(PermissionsExt::from_mode(0o600));
    }
    if is_open(&file.metadata()?) {
        warn_once(format!(
            "other users of this computer may be able to read {}, whose keys can delete your \
             shared documents; run `chmod 600` on it",
            display_path()
        ));
    }
    Ok(())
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
    let lock = dir.join(LOCK_FILE);
    // Only a new file, which can't be a link to another.
    let new = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock);
    if let Ok(file) = new {
        home::give_to_owner_of(dir, &file);
    }
    let _lock = verso_core::store::lock_file(&lock)?;
    let path = dir.join(FILE);
    // A link to the file stays one. If there is none now, one that is made in the
    // meantime isn't followed, but replaced.
    let target = match path.is_symlink() {
        true => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                // Root must not write wherever the directory's owner says.
                if std::fs::metadata(dir)?.uid() != my_uid(dir)? {
                    bail!("it is a link, and the directory it is in belongs to another user");
                }
            }
            path.canonicalize()?
        }
        false => path.clone(),
    };
    let mut lines: Vec<String> = read_file(&path)?.lines().map(String::from).collect();
    change(&mut lines);
    let mut text = lines.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    let parent = target.parent().unwrap_or(dir);
    // Only the user can read a temporary file. The file is replaced as a whole,
    // so a crash can't cost the keys that were in it.
    let mut file = tempfile::Builder::new()
        .prefix(".owner-keys-")
        .tempfile_in(parent)?;
    file.write_all(text.as_bytes())?;
    home::give_to_owner_of(dir, file.as_file());
    file.as_file().sync_all()?;
    file.persist(&target)?;
    // For the new name to last through a power cut too.
    #[cfg(unix)]
    let _ = std::fs::File::open(parent).and_then(|dir| dir.sync_all());
    Ok(())
}

// ---------------------------------------------------------------------------
// Asking the server
// ---------------------------------------------------------------------------

/// Whether the server at `graphql_url` has owner keys. An error if it can't be
/// told: the document would never get a key if that counted as no. Only an
/// answer without `capabilities` is one, not a broken list.
pub(crate) async fn is_supported(graphql_url: &str) -> Result<bool> {
    let answer = graphql_post(graphql_url, remote_api::GET_FEATURES, json!({})).await;
    let data = match answer {
        // As from any server that doesn't know the field.
        Err(e) if e.downcast_ref().is_some_and(is_unknown_field) => return Ok(false),
        answer => answer.context("could not ask the server whether it has owner keys")?,
    };
    anyhow::ensure!(
        data.is_object(),
        "could not ask the server whether it has owner keys: its answer has no data"
    );
    let Some(capabilities) = data.get("capabilities") else {
        return Ok(false);
    };
    let features = capabilities["features"].as_array();
    let features = features.filter(|names| names.iter().all(Value::is_string));
    let names = features.context(
        "could not ask the server whether it has owner keys: it gave no list of its features",
    )?;
    Ok(names.iter().any(|name| name == FEATURE))
}

/// Whether the server refused the query for naming `capabilities`, rather than
/// failed to answer it. Only the latter happens at a place in the answer.
fn is_unknown_field(e: &ServerError) -> bool {
    !e.is_at_a_path && e.messages.iter().any(|m| m.contains("capabilities"))
}

/// The ID of the document that was created with `key`, if there is one. Only for
/// a server that [`is_supported`].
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

    fn path() -> std::path::PathBuf {
        home::verso_home_dir().unwrap().join(FILE)
    }

    fn create(url: &str, initial_head: &str, name: &str) -> Result<OwnerKey> {
        let tmp = tempfile::tempdir().unwrap();
        let copy = Copy {
            store: &Store::init(tmp.path(), "doc").unwrap(),
            name,
            local_id: Some("Ab3xYz09QrSt"),
        };
        super::create(url, initial_head, &copy)
    }

    /// One test, as unit tests can share the state directory.
    #[test]
    fn test_keys_are_found_by_server_and_document() {
        const URL: &str = "https://me:password@keys.example/";
        let key = create(URL, "head1", "doc.md").unwrap();
        assert!(find(URL, "doc1").unwrap().is_none());
        let waiting = unmatched("https://keys.example").unwrap();
        assert_eq!(waiting.len(), 1);
        assert!(waiting[0].key == key && waiting[0].initial_head.as_deref() == Some("head1"));
        assert_eq!(waiting[0].local_id.as_deref(), Some("Ab3xYz09QrSt"));
        assert!(unmatched("https://other.example").unwrap().is_empty());

        set_document(&key, "doc1").unwrap();
        let saved = find("https://KEYS.example", "doc1").unwrap().unwrap();
        assert!(saved.key == key && saved.name.as_deref() == Some("doc.md"));
        assert!(find("https://keys.example", "doc2").unwrap().is_none());
        assert!(find("http://keys.example", "doc1").unwrap().is_none());
        assert!(unmatched(URL).unwrap().is_empty());
        assert!(!std::fs::read_to_string(path())
            .unwrap()
            .contains("password"));

        // Joined with the file of another computer, from before the reply, and
        // with a line from a newer verso.
        edit(|lines| {
            let of_key = lines.iter().find(|line| value_with(line, &key).is_some());
            lines.insert(0, of_key.unwrap().replace("\"doc1\"", "null"));
            lines.extend(["{\"new\":1}".into(), "not JSON".into()]);
        })
        .unwrap();
        assert!(unmatched(URL).unwrap().is_empty());
        let other = create(URL, "head2", "doc.md").unwrap();
        assert!(other != key);
        assert_eq!(unmatched(URL).unwrap().len(), 1);
        // Kept, but not used for another document.
        note_deleted(&other).unwrap();
        assert!(unmatched(URL).unwrap().is_empty());
        let still = unmatched_or_deleted(URL).unwrap();
        assert!(still.len() == 1 && still[0].key == other);
        note_deleted(&key).unwrap();
        assert!(find(URL, "doc1").unwrap().unwrap().key == key);
        let text = std::fs::read_to_string(path()).unwrap();
        assert!(text.contains("{\"new\":1}\nnot JSON\n"), "{text}");
        assert!(text.contains(other.expose()));
    }

    /// Whatever a URL looks like, its keys are those of the server that a request
    /// to it goes to.
    #[test]
    fn test_a_key_belongs_to_the_server_that_is_contacted() {
        const REAL: &str = "https://real.example";
        const CRAFTED: &str = r"https://evil.example\@real.example";
        let matched = create(REAL, "head", "doc.md").unwrap();
        set_document(&matched, "crafted").unwrap();
        create(REAL, "head", "doc.md").unwrap();
        assert!(find(REAL, "crafted").unwrap().is_some());
        assert_eq!(unmatched(REAL).unwrap().len(), 1);
        assert!(find(CRAFTED, "crafted").unwrap().is_none());
        assert!(unmatched(CRAFTED).unwrap().is_empty());

        create(CRAFTED, "head", "doc.md").unwrap();
        assert_eq!(unmatched(REAL).unwrap().len(), 1);
        assert_eq!(
            unmatched("https://evil.example/@real.example")
                .unwrap()
                .len(),
            1
        );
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
        // Only its owner says who can read a file elsewhere.
        std::fs::set_permissions(&real, PermissionsExt::from_mode(0o644)).unwrap();
        read_file(&file).unwrap();
        assert_eq!(mode(), 0o644);
    }

    /// `/etc/hosts` stands for a file that only root can read, and that a user
    /// has root read as theirs.
    #[cfg(unix)]
    #[test]
    fn test_a_file_of_another_user_is_not_read() {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        if std::fs::metadata(tmp.path()).unwrap().uid() == 0 {
            return;
        }
        let file = tmp.path().join(FILE);
        std::os::unix::fs::symlink("/etc/hosts", &file).unwrap();
        let err = format!("{:#}", read_file(&file).unwrap_err());
        assert!(err.contains("another user"), "{err}");
        assert!(write_in(tmp.path(), |_| {}).is_err());
        assert!(file.is_symlink());
    }

    /// As when somebody changes the file while it is being written.
    #[cfg(unix)]
    #[test]
    fn test_a_link_that_appears_while_writing_is_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let (file, other) = (tmp.path().join(FILE), tmp.path().join("other"));
        std::fs::write(&other, "other").unwrap();
        write_in(tmp.path(), |lines| {
            std::os::unix::fs::symlink(&other, &file).unwrap();
            lines.push("{}".into());
        })
        .unwrap();
        assert!(!file.is_symlink());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "other");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{}\n");
    }

    #[tokio::test]
    async fn test_only_a_clear_answer_says_whether_there_are_owner_keys() {
        let unknown = "Unknown field \"capabilities\" on type \"QueryRoot\"";
        let cases = [
            (
                json!({ "data": { "capabilities": { "features": ["x", "ownerKeys"] } } }),
                Some(true),
            ),
            (
                json!({ "data": { "capabilities": { "features": ["x"] } } }),
                Some(false),
            ),
            // An older server.
            (json!({ "data": {} }), Some(false)),
            (json!({ "errors": [{ "message": unknown }] }), Some(false)),
            (
                json!({ "data": null, "errors": [{ "message": unknown }] }),
                Some(false),
            ),
            // One that is broken.
            (json!({ "data": null }), None),
            (json!({ "data": [] }), None),
            (json!({}), None),
            (json!({ "data": { "capabilities": null } }), None),
            (
                json!({ "data": { "capabilities": { "features": null } } }),
                None,
            ),
            (
                json!({ "data": { "capabilities": { "features": [1] } } }),
                None,
            ),
            (
                json!({ "data": null, "errors": [
                { "message": "capabilities: database unavailable", "path": ["capabilities"] },
            ] }),
                None,
            ),
            (json!({ "errors": [{ "message": "internal" }] }), None),
        ];
        for (answer, expected) in cases {
            let reply = answer.clone();
            let app = axum::Router::new().fallback(move || async move { axum::Json(reply) });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/graphql", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            assert_eq!(is_supported(&url).await.ok(), expected, "{answer}");
            server.abort();
        }
    }

    #[test]
    fn test_a_key_is_never_shown() {
        let key = OwnerKey::generate().unwrap();
        assert!(OwnerKey::parse(key.expose()) == Some(key.clone()));
        assert!(OwnerKey::parse(&key.expose().to_uppercase()).is_none());
        assert!(OwnerKey::parse(&key.expose()[1..]).is_none());
        assert_eq!(format!("{key:?}"), "OwnerKey(hidden)");
        let text = format!("bad \"{}\", or {}", key.expose(), &key.expose()[..30]);
        let hidden = |text: &str| redact(text, key.expose());
        assert_eq!(hidden(&text), "bad \"<owner key>\", or <owner key>");
        // Digits without the prefix, whatever is around them.
        let digits = &key.expose()[PREFIX.len()..];
        let text = format!("é{}é, 0x{}, {}", &digits[20..40], digits, &digits[..4]);
        let shown = format!("é<owner key>é, 0x<owner key>, {}", &digits[..4]);
        assert_eq!(hidden(&text), shown);
        assert_eq!(hidden(&digits.to_uppercase()), "<owner key>");
        for text in ["nothing", "", &"0123456789abcdef".repeat(4)] {
            assert_eq!(hidden(text), text);
        }
        // An ID may look like the start of a key, but data has no key either.
        let id = "verso_owner_123";
        let mut answer = json!({
            "errors": [{ "message": key.expose() }, { "message": id }],
            "data": { "a": { "id": id }, "b": key.expose() },
        });
        redact_answer(&mut answer, key.expose());
        let shown = json!({
            "errors": [{ "message": "<owner key>" }, { "message": "<owner key>" }],
            "data": { "a": { "id": id }, "b": "verso_owner_<owner key>" },
        });
        assert_eq!(answer, shown);
    }
}
