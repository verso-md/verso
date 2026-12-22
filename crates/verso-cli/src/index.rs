//! The document index: every document verso has touched on this machine, kept
//! in the `documents` table of `state.db` (see [`crate::state`]).

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior};
use sha2::{Digest, Sha256};
use std::hash::{BuildHasher, Hasher};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::consent::{self, Consents};
use crate::home;
use crate::state;
use crate::sync::SyncTarget;
use crate::time::now_iso8601;
use verso_core::store::Store;

const BASE62: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const LOCAL_ID_LEN: usize = 12;

#[derive(Debug, Clone, PartialEq)]
pub struct IndexEntry {
    pub path: String,
    pub slug: String,
    pub last_seen: String,
    pub local_id: String,
    pub doc_id: Option<String>,
    pub remote_url: Option<String>,
    /// When it was last opened in the daemon's viewer.
    pub last_opened: Option<String>,
    /// Never synced in the background.
    pub excluded: bool,
}

/// The columns [`IndexEntry::from_row`] reads.
const COLUMNS: &str = "path, slug, last_seen, local_id, doc_id, remote_url, last_opened, excluded";

impl IndexEntry {
    fn from_row(row: &Row) -> rusqlite::Result<Self> {
        Ok(IndexEntry {
            path: row.get(0)?,
            slug: row.get(1)?,
            last_seen: row.get(2)?,
            local_id: row.get(3)?,
            doc_id: row.get(4)?,
            remote_url: row.get(5)?,
            last_opened: row.get(6)?,
            excluded: row.get(7)?,
        })
    }
}

/// Generate a random 12-character base62 `local_id`. The caller checks that
/// it isn't in use.
pub(crate) fn random_local_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let mut out = String::with_capacity(LOCAL_ID_LEN);
    while out.len() < LOCAL_ID_LEN {
        // Mix OS-seeded RandomState with wall-clock time, PID, and a
        // monotonic counter, then hash with SHA-256 for uniform bytes.
        let rs1 = std::collections::hash_map::RandomState::new();
        let rs2 = std::collections::hash_map::RandomState::new();
        let mut h1 = rs1.build_hasher();
        let mut h2 = rs2.build_hasher();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        h1.write_u64(seq);
        h2.write_u64(seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));

        let mut hasher = Sha256::new();
        hasher.update(h1.finish().to_le_bytes());
        hasher.update(h2.finish().to_le_bytes());
        hasher.update(std::process::id().to_le_bytes());
        hasher.update(seq.to_le_bytes());
        if let Ok(d) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            hasher.update(d.as_nanos().to_le_bytes());
        }
        push_base62(&mut out, &hasher.finalize());
    }
    out
}

/// The ID `verso serve` gives the document at `file_path`: in the same format
/// as [`random_local_id`], but derived from the path and never written to
/// the index. Deriving it keeps open tabs, bookmarks, and unsaved browser
/// drafts working when the server restarts. `taken` reports IDs already in use.
pub(crate) fn local_id_for_path(file_path: &Path, taken: impl Fn(&str) -> bool) -> String {
    let key = canonicalize_index_path(file_path)
        .unwrap_or_else(|_| file_path.to_string_lossy().into_owned());
    for attempt in 0u64.. {
        let mut hasher = Sha256::new();
        hasher.update(key.as_bytes());
        hasher.update(attempt.to_le_bytes());
        let mut id = String::with_capacity(LOCAL_ID_LEN);
        push_base62(&mut id, &hasher.finalize());
        // A digest can, very rarely, yield too few characters.
        if id.len() == LOCAL_ID_LEN && !taken(&id) {
            return id;
        }
    }
    unreachable!("an unused ID turns up long before u64 attempts")
}

/// Append base62 characters from random `bytes` until `out` is a full ID or
/// the bytes run out.
fn push_base62(out: &mut String, bytes: &[u8]) {
    // Rejection sampling: 248 = 62 * 4 gives exact uniformity over BASE62.
    for &b in bytes.iter().filter(|b| **b < 248) {
        if out.len() == LOCAL_ID_LEN {
            break;
        }
        out.push(BASE62[(b % 62) as usize] as char);
    }
}

/// Normalize a path lexically (resolving `.` and `..` without touching the filesystem).
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Canonicalize a document path for use as an index key so aliases such as
/// `/work/sub/../doc.md` and `/work/doc.md` map to the same entry.
///
/// Only the parent directory is canonicalized; the final filename is preserved
/// so symlinked working copies (`demo.md -> source.md` with `.verso.demo/`)
/// keep their store identity.
pub(crate) fn canonicalize_index_path(file_path: &Path) -> std::io::Result<String> {
    let abs = if file_path.is_absolute() {
        file_path.to_path_buf()
    } else {
        std::env::current_dir()?.join(file_path)
    };

    if let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) {
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            return Ok(canon_parent.join(name).to_string_lossy().into_owned());
        }
    }
    Ok(lexical_normalize(&abs).to_string_lossy().into_owned())
}

/// Canonical form of an indexed path, for telling apart two spellings of one
/// document (see `canonicalize_index_path`).
pub(crate) fn canonical_entry_path(path: &str) -> String {
    canonicalize_index_path(Path::new(path)).unwrap_or_else(|_| path.to_string())
}

fn require_home() -> Result<PathBuf> {
    home::verso_home_dir().context("no home directory (set HOME or VERSO_HOME)")
}

/// Read all index entries, most recently seen first. Creates nothing if there
/// is no index yet.
pub fn read_index() -> Result<Vec<IndexEntry>> {
    match home::verso_home_dir() {
        Some(dir) => read_index_in(&dir),
        None => Ok(Vec::new()),
    }
}

fn read_index_in(home_dir: &Path) -> Result<Vec<IndexEntry>> {
    if !state::exists(home_dir) {
        return Ok(Vec::new());
    }
    read_entries(&state::open_to_read(home_dir)?)
}

fn read_entries(conn: &Connection) -> Result<Vec<IndexEntry>> {
    let sql = format!("SELECT {COLUMNS} FROM documents ORDER BY last_seen DESC");
    let mut query = conn.prepare(&sql)?;
    let entries = query.query_map([], IndexEntry::from_row)?;
    Ok(entries.collect::<rusqlite::Result<_>>()?)
}

/// The index as the daemon reads it: over and over, for as long as it runs.
/// See [`state::Monitor`].
#[derive(Default)]
pub(crate) struct IndexReader(state::Monitor);

impl IndexReader {
    /// The entries, what is known about remotes, and the database's stamp, or
    /// `None` if that is still `last`.
    pub(crate) fn read_if_changed(
        &mut self,
        last: Option<state::Stamp>,
    ) -> Result<Option<(Vec<IndexEntry>, Consents, state::Stamp)>> {
        self.read_if_changed_in(&require_home()?, last)
    }

    fn read_if_changed_in(
        &mut self,
        home_dir: &Path,
        last: Option<state::Stamp>,
    ) -> Result<Option<(Vec<IndexEntry>, Consents, state::Stamp)>> {
        let (stamp, conn) = self.0.check(home_dir)?;
        if last == Some(stamp) {
            return Ok(None);
        }
        Ok(Some((read_entries(conn)?, Consents::read(conn)?, stamp)))
    }
}

/// Find the local copy of the document `doc_id` to use for the server `url`:
/// the most recently seen one whose file exists, but rather one from that
/// server, as another may use the same ID. Returns `None` if there is none.
pub fn find_local_copy(url: &str, doc_id: &str) -> Result<Option<IndexEntry>> {
    match home::verso_home_dir() {
        Some(dir) => find_local_copy_in(&dir, url, doc_id),
        None => Ok(None),
    }
}

fn find_local_copy_in(home_dir: &Path, url: &str, doc_id: &str) -> Result<Option<IndexEntry>> {
    // Most recent first.
    let mut copies = read_index_in(home_dir)?;
    copies.retain(|e| e.doc_id.as_deref() == Some(doc_id) && Path::new(&e.path).exists());
    let same_server = copies.iter().position(|e| is_for(e, url, doc_id));
    Ok(copies.into_iter().nth(same_server.unwrap_or(0)))
}

/// Record the document at `file_path` in the global index as just seen,
/// keeping its `local_id` and flags, and its `doc_id` and `remote_url` unless
/// new ones are given. Those are then known as a remote used from this
/// machine ([`consent::note_set_up`]).
///
/// A failure is only a warning: it must never break normal commands.
pub fn upsert(file_path: &Path, slug: &str, doc_id: Option<&str>, remote_url: Option<&str>) {
    let result = state::print_warnings(|w| try_upsert(file_path, slug, doc_id, remote_url, w));
    if let Err(e) = result {
        eprintln!("warning: could not update the document index: {e:#}");
    }
}

/// [`upsert`], leaving it to the caller to show a failure, which must only be a
/// warning, and what is added to `warnings`. Does nothing without a home
/// directory.
pub(crate) fn try_upsert(
    file_path: &Path,
    slug: &str,
    doc_id: Option<&str>,
    remote_url: Option<&str>,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let Some(dir) = home::verso_home_dir() else {
        return Ok(());
    };
    let path = canonicalize_index_path(file_path)?;
    let remotes = Remotes::at(&path)?;
    write_with(&mut state::open_with(&dir, warnings)?, &dir, |tx| {
        record(tx, &path, slug, doc_id, remote_url, &remotes, warnings).map(|_| ())
    })
}

#[cfg(test)]
fn upsert_in(
    home_dir: &Path,
    file_path: &Path,
    slug: &str,
    doc_id: Option<&str>,
    remote_url: Option<&str>,
) -> Result<IndexEntry> {
    let path = canonicalize_index_path(file_path)?;
    let remotes = Remotes::at(&path)?;
    write(home_dir, |tx| {
        record(
            tx,
            &path,
            slug,
            doc_id,
            remote_url,
            &remotes,
            &mut Vec::new(),
        )
    })
}

/// Upsert the documents the daemon was asked to open, all or none. Returns
/// the resulting entries, one per document in order.
pub(crate) fn register(docs: &[(PathBuf, String)]) -> Result<Vec<IndexEntry>> {
    register_in(&require_home()?, docs)
}

fn register_in(home_dir: &Path, docs: &[(PathBuf, String)]) -> Result<Vec<IndexEntry>> {
    let is_known =
        |path: &str| -> Result<bool> { Ok(find(&state::open(home_dir)?, "path", path)?.is_some()) };
    let docs = docs
        .iter()
        .map(|(path, slug)| {
            let path = canonicalize_index_path(path)?;
            let remotes = match Remotes::at_briefly(&path) {
                // Worth a wait only to see whether it is one that was excluded
                // elsewhere. A known one keeps the remote it has.
                Err(e) if crate::catalog::is_held(&e) && !is_known(&path)? => Remotes::at(&path),
                remotes => remotes,
            };
            // It can be opened whatever its config is like.
            Ok((path, slug, remotes.unwrap_or_default()))
        })
        .collect::<Result<Vec<_>>>()?;
    state::print_warnings(|warnings| {
        write(home_dir, |tx| {
            docs.iter()
                .map(|(path, slug, remotes)| record(tx, path, slug, None, None, remotes, warnings))
                .collect()
        })
    })
}

/// Run `f` in a transaction that holds the write lock from the start, so what
/// it reads can't change before it writes.
fn write<T>(home_dir: &Path, f: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
    write_with(&mut state::open(home_dir)?, home_dir, f)
}

/// [`write`], in the state directory.
pub(crate) fn write_home<T>(f: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
    write(&require_home()?, f)
}

fn write_with<T>(
    conn: &mut Connection,
    home_dir: &Path,
    f: impl FnOnce(&Transaction) -> Result<T>,
) -> Result<T> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // A newer verso may have migrated the database since it was opened.
    state::check_version(state::user_version(&tx)?, home_dir)?;
    let result = f(&tx)?;
    tx.commit()?;
    Ok(result)
}

/// [`upsert_row`], and if the path is new, exclude the document if it was
/// excluded where it was before ([`was_excluded_elsewhere`]). `warnings` then
/// says so. The document's remote, one of `remotes`, is noted each time, to
/// recognize the entry by once the document has moved.
fn record(
    tx: &Transaction,
    path: &str,
    slug: &str,
    doc_id: Option<&str>,
    remote_url: Option<&str>,
    remotes: &Remotes,
    warnings: &mut Vec<String>,
) -> Result<IndexEntry> {
    let is_new = find(tx, "path", path)?.is_none();
    let entry = upsert_row(tx, path, slug, doc_id, remote_url)?;
    if let (Some(doc_id), Some(url)) = (doc_id.filter(|id| !id.is_empty()), remote_url) {
        consent::note_set_up(tx, url, doc_id)?;
    }
    if is_new && was_excluded_elsewhere(tx, path, remotes)? {
        warnings.push(format!(
            "{path} is excluded from background sync, as it was at another path\n  \
             hint: to allow it, run `verso daemon include` on it"
        ));
        set_excluded_row(tx, &entry, remotes, true)?;
    } else if entry.excluded || !remotes.has_remote_of(&entry) {
        // Otherwise it may be one that a command was just given.
        note_remote(tx, &entry, remotes)?;
    }
    Ok(find(tx, "local_id", &entry.local_id)?.unwrap_or(entry))
}

/// The remotes in a document's config that have a document, and the one it
/// syncs with. Read before the database is locked, as reading may have to wait
/// for the store's lock.
#[derive(Default)]
struct Remotes {
    all: Vec<verso_core::store::RemoteConfig>,
    target: Option<SyncTarget>,
}

impl Remotes {
    /// Those of the document at `path`. None if it is gone or has no store.
    fn at(path: &str) -> Result<Self> {
        match Store::open_for_file(Path::new(path)) {
            Ok(store) => Ok(Self::of(store.read_config()?)),
            Err(_) => Ok(Self::default()),
        }
    }

    /// [`Self::at`], but giving up soon when another process holds the store's
    /// lock ([`crate::catalog::is_held`]).
    fn at_briefly(path: &str) -> Result<Self> {
        let Ok(store) = Store::open_for_file(Path::new(path)) else {
            return Ok(Self::default());
        };
        let _guard = crate::catalog::lock_briefly(&store)?;
        Ok(Self::of(store.read_config()?))
    }

    fn of(config: verso_core::store::Config) -> Self {
        let target = SyncTarget::of(&config);
        let has_document = |r: &verso_core::store::RemoteConfig| !r.doc_id.is_empty();
        let all = config.remotes.into_values().filter(has_document).collect();
        Remotes { all, target }
    }

    fn has_remote_of(&self, entry: &IndexEntry) -> bool {
        let is_noted = |r: &verso_core::store::RemoteConfig| is_for(entry, &r.url, &r.doc_id);
        self.all.iter().any(is_noted)
    }
}

/// Whether `entry` is noted as being for the document `doc_id` on the server
/// `url`.
fn is_for(entry: &IndexEntry, url: &str, doc_id: &str) -> bool {
    let noted = entry.remote_url.as_deref().unwrap_or_default();
    entry.doc_id.as_deref() == Some(doc_id)
        && noted.trim_end_matches('/') == url.trim_end_matches('/')
}

/// Whether the document at `path`, which has no entry of its own yet, was
/// moved or copied from where it is excluded. It is taken for the same one if
/// it has the same remote document. Of the entries for that, the ones whose
/// file is gone say where it was moved from, and the last used of them
/// decides. Without any, it is a copy, and one excluded entry is enough.
fn was_excluded_elsewhere(tx: &Transaction, path: &str, remotes: &Remotes) -> Result<bool> {
    let mut gone: Option<IndexEntry> = None;
    let mut is_any_excluded = false;
    for remote in &remotes.all {
        for entry in entries_elsewhere(tx, path, &remote.url, &remote.doc_id)? {
            is_any_excluded |= entry.excluded;
            let is_later = gone.as_ref().is_none_or(|g| g.last_seen < entry.last_seen);
            if is_later && !Path::new(&entry.path).exists() {
                gone = Some(entry);
            }
        }
    }
    Ok(gone.map_or(is_any_excluded, |g| g.excluded))
}

/// The entries at paths other than `path` for the document `doc_id` on the
/// server `url`.
fn entries_elsewhere(
    tx: &Transaction,
    path: &str,
    url: &str,
    doc_id: &str,
) -> Result<Vec<IndexEntry>> {
    let sql = format!("SELECT {COLUMNS} FROM documents WHERE doc_id = ?1 AND path <> ?2");
    let mut query = tx.prepare(&sql)?;
    let entries = query.query_map((doc_id, path), IndexEntry::from_row)?;
    let mut entries = entries.collect::<rusqlite::Result<Vec<_>>>()?;
    entries.retain(|e| is_for(e, url, doc_id));
    Ok(entries)
}

/// Put the remote in the document's config, which may have been edited, in its
/// row.
fn note_remote(tx: &Transaction, entry: &IndexEntry, remotes: &Remotes) -> Result<()> {
    if let Some(target) = &remotes.target {
        tx.execute(
            "UPDATE documents SET doc_id = ?2, remote_url = ?3 WHERE local_id = ?1",
            (&entry.local_id, &target.doc_id, &target.url),
        )?;
    }
    Ok(())
}

/// Set the flag, and note the document's remote, so that it can be recognized
/// at another path.
///
/// Excluding it also excludes its entries whose file is gone, or it would sync
/// again once it is moved back. Including it leaves them alone: one of them may
/// be a copy the user excluded, on a disk that isn't there now.
fn set_excluded_row(
    tx: &Transaction,
    entry: &IndexEntry,
    remotes: &Remotes,
    excluded: bool,
) -> Result<()> {
    if excluded {
        // The noted one counts too: the file may be elsewhere by now.
        let noted = entry.remote_url.as_deref().zip(entry.doc_id.as_deref());
        let configured = remotes.all.iter().map(|r| (&*r.url, &*r.doc_id));
        for (url, doc_id) in configured.chain(noted) {
            for other in entries_elsewhere(tx, &entry.path, url, doc_id)? {
                if !Path::new(&other.path).exists() {
                    set_flag(tx, &other.local_id, "excluded", true)?;
                }
            }
        }
    }
    note_remote(tx, entry, remotes)?;
    set_flag(tx, &entry.local_id, "excluded", excluded)?;
    Ok(())
}

fn upsert_row(
    tx: &Transaction,
    path: &str,
    slug: &str,
    doc_id: Option<&str>,
    remote_url: Option<&str>,
) -> Result<IndexEntry> {
    // Used only if the path is new.
    let local_id = loop {
        let id = random_local_id();
        if find(tx, "local_id", &id)?.is_none() {
            break id;
        }
    };
    // In the DO UPDATE, `excluded` is the row that wasn't inserted, not the
    // column.
    let sql = format!(
        "INSERT INTO documents (local_id, path, slug, doc_id, remote_url, last_seen)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (path) DO UPDATE SET
             slug = excluded.slug,
             doc_id = COALESCE(excluded.doc_id, doc_id),
             remote_url = COALESCE(excluded.remote_url, remote_url),
             last_seen = excluded.last_seen
         RETURNING {COLUMNS}"
    );
    let values = (local_id, path, slug, doc_id, remote_url, now_iso8601());
    Ok(tx.query_row(&sql, values, IndexEntry::from_row)?)
}

/// The entry whose `column`, a unique one, is `value`.
fn find(conn: &Connection, column: &str, value: &str) -> rusqlite::Result<Option<IndexEntry>> {
    let sql = format!("SELECT {COLUMNS} FROM documents WHERE {column} = ?1");
    conn.query_row(&sql, [value], IndexEntry::from_row)
        .optional()
}

/// Record the document at `file_path`, and whether background sync leaves it
/// alone. For `verso daemon exclude` and `include`, which work whether or not
/// the daemon runs.
pub(crate) fn exclude(file_path: &Path, slug: &str, excluded: bool) -> Result<()> {
    exclude_in(&require_home()?, file_path, slug, excluded)
}

fn exclude_in(home_dir: &Path, file_path: &Path, slug: &str, excluded: bool) -> Result<()> {
    let path = canonicalize_index_path(file_path)?;
    let remotes = Remotes::at(&path)?;
    write(home_dir, |tx| {
        let entry = upsert_row(tx, &path, slug, None, None)?;
        set_excluded_row(tx, &entry, &remotes, excluded)
    })
}

/// Exclude or include the document `local_id`. Returns whether there is one.
pub(crate) fn set_excluded(local_id: &str, excluded: bool) -> Result<bool> {
    let home_dir = require_home()?;
    let Some(known) = find(&state::open(&home_dir)?, "local_id", local_id)? else {
        return Ok(false);
    };
    let remotes = Remotes::at(&known.path)?;
    write(&home_dir, |tx| {
        let Some(entry) = find(tx, "local_id", local_id)? else {
            return Ok(false);
        };
        set_excluded_row(tx, &entry, &remotes, excluded)?;
        Ok(true)
    })
}

/// Whether the document `local_id` is excluded, as the database has it now.
pub(crate) fn is_excluded(local_id: &str) -> Result<bool> {
    is_excluded_in(&require_home()?, "local_id", local_id)
}

/// [`is_excluded`], for the document at `file_path`.
pub(crate) fn is_path_excluded(file_path: &Path) -> Result<bool> {
    let path = canonicalize_index_path(file_path)?;
    is_excluded_in(&require_home()?, "path", &path)
}

fn is_excluded_in(home_dir: &Path, column: &str, value: &str) -> Result<bool> {
    if !state::exists(home_dir) {
        return Ok(false);
    }
    let entry = find(&state::open_to_read(home_dir)?, column, value)?;
    Ok(entry.is_some_and(|e| e.excluded))
}

/// Record that the document `local_id` was just opened in the viewer.
pub(crate) fn mark_opened(local_id: &str) -> Result<()> {
    mark_opened_in(&require_home()?, local_id)
}

fn mark_opened_in(home_dir: &Path, local_id: &str) -> Result<()> {
    write(home_dir, |tx| {
        let sql = "UPDATE documents SET last_opened = ?2 WHERE local_id = ?1";
        tx.execute(sql, (local_id, now_iso8601()))?;
        Ok(())
    })
}

// The functions below have no callers until the UI can manage documents.

/// Record that the document `local_id` is now at `file_path`, keeping its ID
/// and flags. Returns its new entry, or `None` if there is no such document.
///
/// Commands may already have recorded the document at its new path, as another
/// one. That entry is merged into this one, and its ID goes away. The result
/// is pinned or excluded if either was, so an opt-out of syncing isn't lost.
#[allow(dead_code)]
pub(crate) fn relocate(local_id: &str, file_path: &Path) -> Result<Option<IndexEntry>> {
    relocate_in(&require_home()?, local_id, file_path)
}

fn relocate_in(home_dir: &Path, local_id: &str, file_path: &Path) -> Result<Option<IndexEntry>> {
    let path = canonicalize_index_path(file_path)?;
    let slug = Path::new(&path)
        .file_stem()
        .with_context(|| format!("not a file: {path}"))?
        .to_string_lossy()
        .into_owned();
    write(home_dir, |tx| {
        if find(tx, "local_id", local_id)?.is_none() {
            return Ok(None);
        }
        // MAX is NULL if either value is.
        tx.execute(
            "UPDATE documents SET
                 -- An ID means nothing on another server, so a URL is only
                 -- taken with its ID, or for the same one.
                 doc_id = COALESCE(documents.doc_id, other.doc_id),
                 remote_url = CASE
                     WHEN documents.doc_id IS other.doc_id
                         THEN COALESCE(documents.remote_url, other.remote_url)
                     WHEN documents.doc_id IS NULL THEN other.remote_url
                     ELSE documents.remote_url
                 END,
                 pinned = MAX(documents.pinned, other.pinned),
                 excluded = MAX(documents.excluded, other.excluded),
                 last_seen = MAX(documents.last_seen, other.last_seen),
                 last_opened = COALESCE(MAX(documents.last_opened, other.last_opened),
                     documents.last_opened, other.last_opened),
                 last_local_commit = COALESCE(
                     MAX(documents.last_local_commit, other.last_local_commit),
                     documents.last_local_commit, other.last_local_commit),
                 last_remote_activity = COALESCE(
                     MAX(documents.last_remote_activity, other.last_remote_activity),
                     documents.last_remote_activity, other.last_remote_activity)
             FROM documents AS other
             WHERE documents.local_id = ?1 AND other.path = ?2 AND other.local_id <> ?1",
            (local_id, &path),
        )?;
        tx.execute(
            "DELETE FROM documents WHERE path = ?2 AND local_id <> ?1",
            (local_id, &path),
        )?;
        tx.execute(
            "UPDATE documents SET path = ?2, slug = ?3 WHERE local_id = ?1",
            (local_id, &path, &slug),
        )?;
        Ok(find(tx, "local_id", local_id)?)
    })
}

/// Remove the document `local_id` from the index. Its files are left alone,
/// and the next command that writes to it adds it again, with a new ID.
/// Returns whether it was there.
#[allow(dead_code)]
pub(crate) fn forget(local_id: &str) -> Result<bool> {
    forget_in(&require_home()?, local_id)
}

fn forget_in(home_dir: &Path, local_id: &str) -> Result<bool> {
    write(home_dir, |tx| {
        let sql = "DELETE FROM documents WHERE local_id = ?1";
        Ok(tx.execute(sql, [local_id])? > 0)
    })
}

/// Each returns whether there is such a document.
#[allow(dead_code)]
pub(crate) fn set_pinned(local_id: &str, pinned: bool) -> Result<bool> {
    set_flag_in(&require_home()?, local_id, "pinned", pinned)
}

#[allow(dead_code)]
pub(crate) fn set_archived(local_id: &str, archived: bool) -> Result<bool> {
    set_flag_in(&require_home()?, local_id, "archived", archived)
}

fn set_flag_in(home_dir: &Path, local_id: &str, column: &str, value: bool) -> Result<bool> {
    write(home_dir, |tx| set_flag(tx, local_id, column, value))
}

fn set_flag(tx: &Transaction, local_id: &str, column: &str, value: bool) -> Result<bool> {
    let sql = format!("UPDATE documents SET {column} = ?2 WHERE local_id = ?1");
    Ok(tx.execute(&sql, (local_id, value))? > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn test_local_id_for_path_is_stable_and_avoids_taken_ids() {
        let path = Path::new("/work/notes/doc.md");
        let id = local_id_for_path(path, |_| false);
        assert_eq!(id.len(), LOCAL_ID_LEN);
        assert!(id.bytes().all(|b| BASE62.contains(&b)));
        assert_eq!(local_id_for_path(path, |_| false), id);
        // Another spelling of the same path is the same document.
        let alias = Path::new("/work/notes/../notes/doc.md");
        assert_eq!(local_id_for_path(alias, |_| false), id);
        assert_ne!(local_id_for_path(Path::new("/work/doc.md"), |_| false), id);
        let next = local_id_for_path(path, |taken| taken == id);
        assert_ne!(next, id);
        assert_eq!(next.len(), LOCAL_ID_LEN);
    }

    #[cfg(unix)]
    #[test]
    fn test_upsert_preserves_symlinked_working_copy_filename() {
        let tmp = tempfile::tempdir().unwrap();
        let home_dir = tmp.path().join("verso-home");
        let work_dir = tmp.path().join("work");
        std::fs::create_dir_all(&work_dir).unwrap();

        let target = work_dir.join("source.md");
        let link = work_dir.join("demo.md");
        std::fs::write(&target, "# Source\n").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let entry = upsert_in(&home_dir, &link, "demo", None, None).unwrap();
        assert!(
            entry.path.ends_with("/demo.md"),
            "symlinked working copy should keep its filename, got: {}",
            entry.path
        );
    }

    /// A state directory that doesn't exist yet, and a directory of documents.
    struct Env {
        tmp: tempfile::TempDir,
    }

    impl Env {
        fn new() -> Self {
            Env {
                tmp: tempfile::tempdir().unwrap(),
            }
        }

        fn home(&self) -> PathBuf {
            self.tmp.path().join("home")
        }

        /// The canonical path of a new file.
        fn doc(&self, name: &str) -> PathBuf {
            let path = std::fs::canonicalize(self.tmp.path()).unwrap().join(name);
            std::fs::write(&path, "# Doc\n").unwrap();
            path
        }

        fn add(&self, path: &Path) -> IndexEntry {
            upsert_in(&self.home(), path, "doc", None, None).unwrap()
        }

        fn flags(&self, local_id: &str) -> (bool, bool, bool) {
            let sql = "SELECT pinned, excluded, archived FROM documents WHERE local_id = ?1";
            let conn = state::open(&self.home()).unwrap();
            conn.query_row(sql, [local_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
        }
    }

    #[test]
    fn test_upsert_keeps_what_it_is_not_given() {
        let env = Env::new();
        let doc = env.doc("a.md");
        let first = upsert_in(&env.home(), &doc, "a", Some("d1"), Some("https://one")).unwrap();
        assert_eq!(first.local_id.len(), LOCAL_ID_LEN);
        for column in ["pinned", "excluded", "archived"] {
            assert!(set_flag_in(&env.home(), &first.local_id, column, true).unwrap());
        }

        // Another spelling of the same path.
        std::fs::create_dir(env.tmp.path().join("sub")).unwrap();
        let alias = env.tmp.path().join("sub/../a.md");
        let again = upsert_in(&env.home(), &alias, "b", None, None).unwrap();
        assert!(again.last_seen >= first.last_seen);
        let expected = IndexEntry {
            slug: "b".into(),
            last_seen: again.last_seen.clone(),
            excluded: true,
            ..first.clone()
        };
        assert_eq!(again, expected);
        assert_eq!(env.flags(&first.local_id), (true, true, true));

        let moved = upsert_in(&env.home(), &doc, "b", Some("d2"), Some("https://two")).unwrap();
        assert_eq!(moved.local_id, first.local_id);
        assert_eq!(moved.doc_id.as_deref(), Some("d2"));
        assert_eq!(moved.remote_url.as_deref(), Some("https://two"));
        assert_eq!(read_index_in(&env.home()).unwrap(), [moved]);
    }

    #[test]
    fn test_reads_create_nothing() {
        let env = Env::new();
        assert!(read_index_in(&env.home()).unwrap().is_empty());
        assert!(find_local_copy_in(&env.home(), "https://a.example", "d")
            .unwrap()
            .is_none());
        assert!(!env.home().exists());
        std::fs::create_dir(env.home()).unwrap();
        assert!(read_index_in(&env.home()).unwrap().is_empty());
        assert_eq!(std::fs::read_dir(env.home()).unwrap().count(), 0);
    }

    #[test]
    fn test_the_local_copy_is_the_most_recent_that_exists() {
        let env = Env::new();
        let add = |name: &str, url: &str, seen: &str| {
            let path = env.doc(name);
            let id = env.add(&path).local_id;
            let sql = "UPDATE documents SET doc_id = 'd', remote_url = ?2, last_seen = ?3
                       WHERE local_id = ?1";
            let conn = state::open(&env.home()).unwrap();
            conn.execute(sql, (id, url, seen)).unwrap();
            path
        };
        const URL: &str = "https://a.example";
        let find = |doc_id: &str| {
            let found = find_local_copy_in(&env.home(), URL, doc_id).unwrap();
            found.map(|e| e.path.rsplit('/').next().unwrap().to_string())
        };
        add("elsewhere.md", "https://b.example", "2026-03-01");
        assert_eq!(find("d").as_deref(), Some("elsewhere.md"), "the only one");
        add("old.md", "https://a.example/", "2026-01-01");
        let new = add("new.md", URL, "2026-02-01");
        assert_eq!(find("d").as_deref(), Some("new.md"));
        std::fs::remove_file(new).unwrap();
        assert_eq!(find("d").as_deref(), Some("old.md"), "still there");
        assert_eq!(find("other"), None);
    }

    #[test]
    fn test_flags_are_set_one_at_a_time() {
        let env = Env::new();
        let id = env.add(&env.doc("a.md")).local_id;
        let set = |column, value| set_flag_in(&env.home(), &id, column, value).unwrap();
        assert!(set("excluded", true));
        assert_eq!(env.flags(&id), (false, true, false));
        assert!(set("excluded", false) && set("archived", true));
        assert_eq!(env.flags(&id), (false, false, true));
        assert!(!set_flag_in(&env.home(), "unknown", "pinned", true).unwrap());
    }

    #[test]
    fn test_forget_removes_only_that_document() {
        let env = Env::new();
        let (a, b) = (env.doc("a.md"), env.doc("b.md"));
        let (id, kept) = (env.add(&a).local_id, env.add(&b));
        assert!(forget_in(&env.home(), &id).unwrap());
        assert!(!forget_in(&env.home(), &id).unwrap());
        assert_eq!(read_index_in(&env.home()).unwrap(), [kept]);
        assert_ne!(env.add(&a).local_id, id);
    }

    #[test]
    fn test_excluding_a_document_records_it_and_is_seen_at_once() {
        let env = Env::new();
        let doc = env.doc("a.md");
        let path = canonicalize_index_path(&doc).unwrap();
        let is_excluded = || is_excluded_in(&env.home(), "path", &path).unwrap();
        assert!(!is_excluded(), "no index yet");
        exclude_in(&env.home(), &doc, "a", true).unwrap();
        assert!(is_excluded());
        // Writing to it later doesn't include it again.
        let entry = env.add(&doc);
        assert!(entry.excluded && entry.last_opened.is_none());
        mark_opened_in(&env.home(), &entry.local_id).unwrap();
        assert!(read_index_in(&env.home()).unwrap()[0].last_opened.is_some());
        exclude_in(&env.home(), &doc, "a", false).unwrap();
        assert!(!is_excluded());
    }

    #[test]
    fn test_relocate_keeps_the_id_and_flags() {
        let env = Env::new();
        let (old, new) = (env.doc("old.md"), env.doc("new.md"));
        let entry = upsert_in(&env.home(), &old, "old", Some("d"), None).unwrap();
        set_flag_in(&env.home(), &entry.local_id, "pinned", true).unwrap();

        let moved = relocate_in(&env.home(), &entry.local_id, &new).unwrap();
        let expected = IndexEntry {
            path: new.to_string_lossy().into_owned(),
            slug: "new".into(),
            ..entry.clone()
        };
        assert_eq!(moved, Some(expected.clone()));
        assert_eq!(env.flags(&entry.local_id), (true, false, false));
        // To where it already is.
        let again = relocate_in(&env.home(), &entry.local_id, &new).unwrap();
        assert_eq!(again, Some(expected.clone()));
        assert_eq!(read_index_in(&env.home()).unwrap(), [expected]);
        assert_eq!(relocate_in(&env.home(), "unknown", &old).unwrap(), None);
    }

    #[test]
    fn test_relocate_takes_over_the_entry_at_the_new_path() {
        let env = Env::new();
        let (old, new) = (env.doc("old.md"), env.doc("new.md"));
        let entry = env.add(&old);
        // Moved by hand, then committed and shared there.
        let other = upsert_in(&env.home(), &new, "new", Some("d"), Some("https://one")).unwrap();
        set_flag_in(&env.home(), &other.local_id, "excluded", true).unwrap();
        let sql = "UPDATE documents SET last_opened = '5' WHERE local_id = ?1";
        let conn = state::open(&env.home()).unwrap();
        conn.execute(sql, [&other.local_id]).unwrap();

        let moved = relocate_in(&env.home(), &entry.local_id, &new).unwrap();
        let expected = IndexEntry {
            local_id: entry.local_id,
            excluded: true,
            last_opened: Some("5".into()),
            ..other
        };
        assert_eq!(moved, Some(expected.clone()));
        assert_eq!(env.flags(&expected.local_id), (false, true, false));
        assert_eq!(read_index_in(&env.home()).unwrap(), [expected]);
        let opened: String = conn
            .query_row("SELECT last_opened FROM documents", [], |r| r.get(0))
            .unwrap();
        assert_eq!(opened, "5");
    }

    #[test]
    fn test_concurrent_upserts_agree_on_ids() {
        let env = Env::new();
        let shared = env.doc("shared.md");
        let ids: HashSet<String> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|t| {
                    let (env, shared) = (&env, &shared);
                    scope.spawn(move || {
                        let own = env.doc(&format!("doc-{t}.md"));
                        let mut ids = HashSet::new();
                        for _ in 0..5 {
                            ids.insert(env.add(shared).local_id);
                            let doc_id = format!("d-{t}");
                            upsert_in(&env.home(), &own, "own", Some(&doc_id), None).unwrap();
                        }
                        ids
                    })
                })
                .collect();
            threads
                .into_iter()
                .flat_map(|t| t.join().unwrap())
                .collect()
        });
        assert_eq!(ids.len(), 1, "one document got several IDs: {ids:?}");
        let all = read_index_in(&env.home()).unwrap();
        assert_eq!(all.len(), 9);
        assert_eq!(all.iter().filter(|e| e.doc_id.is_some()).count(), 8);
    }

    #[test]
    fn test_the_reader_notices_other_connections_only() {
        let env = Env::new();
        let doc = env.doc("a.md");
        let entry = env.add(&doc);
        let mut reader = IndexReader::default();
        let mut read = |last| reader.read_if_changed_in(&env.home(), last).unwrap();
        let (entries, _, stamp) = read(None).unwrap();
        assert_eq!(entries, [entry]);
        assert!(read(Some(stamp)).is_none());

        // The reader's connection keeps the WAL from being copied back, so
        // these change nothing in `state.db`.
        let db = || std::fs::read(env.home().join("state.db")).unwrap();
        let before = db();
        let entry = env.add(&doc);
        assert_eq!(db(), before);
        let (entries, _, stamp) = read(Some(stamp)).unwrap();
        assert_eq!(entries, [entry]);
        read_index_in(&env.home()).unwrap();
        assert!(read(Some(stamp)).is_none(), "a read isn't a change");
    }

    #[cfg(unix)]
    #[test]
    fn test_the_reader_notices_that_the_database_was_replaced() {
        let env = Env::new();
        env.add(&env.doc("a.md"));
        let mut reader = IndexReader::default();
        let (_, _, stamp) = reader
            .read_if_changed_in(&env.home(), None)
            .unwrap()
            .unwrap();
        std::fs::remove_dir_all(env.home()).unwrap();
        let entry = env.add(&env.doc("b.md"));
        let (entries, _, stamp) = reader
            .read_if_changed_in(&env.home(), Some(stamp))
            .unwrap()
            .unwrap();
        assert_eq!(entries, [entry]);
        assert!(reader
            .read_if_changed_in(&env.home(), Some(stamp))
            .unwrap()
            .is_none());
    }

    #[test]
    fn test_relocate_takes_a_url_only_with_its_id() {
        type Remote = (Option<&'static str>, Option<&'static str>);
        let (one, two) = (Some("https://one"), Some("https://two"));
        let cases: [(Remote, Remote, Remote); 5] = [
            ((None, None), (Some("d"), two), (Some("d"), two)),
            ((Some("d"), None), (Some("d"), two), (Some("d"), two)),
            ((Some("d"), None), (Some("other"), two), (Some("d"), None)),
            ((Some("d"), one), (Some("d"), two), (Some("d"), one)),
            ((Some("d"), one), (None, None), (Some("d"), one)),
        ];
        for (own, other, expected) in cases {
            let env = Env::new();
            let (old, new) = (env.doc("old.md"), env.doc("new.md"));
            let id = upsert_in(&env.home(), &old, "old", own.0, own.1)
                .unwrap()
                .local_id;
            upsert_in(&env.home(), &new, "new", other.0, other.1).unwrap();
            let moved = relocate_in(&env.home(), &id, &new).unwrap().unwrap();
            let remote = (moved.doc_id.as_deref(), moved.remote_url.as_deref());
            assert_eq!(remote, expected, "{own:?} onto {other:?}");
        }
    }

    #[test]
    fn test_a_write_is_refused_once_a_newer_verso_migrated_the_database() {
        let env = Env::new();
        let entry = env.add(&env.doc("a.md"));
        let mut conn = state::open(&env.home()).unwrap();
        // After this connection's own check.
        let newer = state::open(&env.home()).unwrap();
        newer.pragma_update(None, "user_version", 99).unwrap();
        let result = write_with(&mut conn, &env.home(), |tx| {
            Ok(tx.execute("DELETE FROM documents", [])?)
        });
        let error = result.unwrap_err().to_string();
        assert!(error.contains("newer version of verso"), "{error}");
        assert_eq!(read_entries(&newer).unwrap(), [entry]);
    }
}
