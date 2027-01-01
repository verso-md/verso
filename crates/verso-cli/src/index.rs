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
use verso_core::store::{Config, Store};

const BASE62: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
pub(crate) const LOCAL_ID_LEN: usize = 12;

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
    /// Always among the documents synced as soon as either side changes.
    pub pinned: bool,
    /// Left out of the daemon's list and of searches, and never synced in the
    /// background.
    pub archived: bool,
}

/// The columns [`IndexEntry::from_row`] reads.
const COLUMNS: &str =
    "path, slug, last_seen, local_id, doc_id, remote_url, last_opened, excluded, \
                       pinned, archived";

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
            pinned: row.get(8)?,
            archived: row.get(9)?,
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
///
/// The index has only valid Unicode, so other bytes are replaced, and the result can
/// then be the path of another file. To open the file, use [`canonicalize_path`].
pub(crate) fn canonicalize_index_path(file_path: &Path) -> std::io::Result<String> {
    Ok(canonicalize_path(file_path)?.to_string_lossy().into_owned())
}

/// [`canonicalize_index_path`], but with the path as it is on disk.
pub(crate) fn canonicalize_path(file_path: &Path) -> std::io::Result<PathBuf> {
    let abs = if file_path.is_absolute() {
        file_path.to_path_buf()
    } else {
        std::env::current_dir()?.join(file_path)
    };

    if let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) {
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            return Ok(canon_parent.join(name));
        }
    }
    Ok(lexical_normalize(&abs))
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

/// [`read_index`] without the archived documents.
pub fn read_unarchived() -> Result<Vec<IndexEntry>> {
    match home::verso_home_dir() {
        Some(dir) => read_unarchived_in(&dir),
        None => Ok(Vec::new()),
    }
}

fn read_unarchived_in(home_dir: &Path) -> Result<Vec<IndexEntry>> {
    if !state::exists(home_dir) {
        return Ok(Vec::new());
    }
    read_entries_where(&state::open_to_read(home_dir)?, "archived = 0")
}

fn read_entries(conn: &Connection) -> Result<Vec<IndexEntry>> {
    read_entries_where(conn, "TRUE")
}

fn read_entries_where(conn: &Connection, condition: &str) -> Result<Vec<IndexEntry>> {
    let sql = format!("SELECT {COLUMNS} FROM documents WHERE {condition} ORDER BY last_seen DESC");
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
/// Leaves it to the caller to show what is added to `warnings`.
pub(crate) fn find_local_copy(
    url: &str,
    doc_id: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<IndexEntry>> {
    match home::verso_home_dir() {
        Some(dir) => find_local_copy_in(&dir, url, doc_id, warnings),
        None => Ok(None),
    }
}

fn find_local_copy_in(
    home_dir: &Path,
    url: &str,
    doc_id: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<IndexEntry>> {
    if !state::exists(home_dir) {
        return Ok(None);
    }
    let conn = state::open_to_read_with(home_dir, warnings)?;
    let sql = format!("SELECT {COLUMNS} FROM documents WHERE doc_id = ?1 ORDER BY last_seen DESC");
    let mut query = conn.prepare(&sql)?;
    let copies = query.query_map([doc_id], IndexEntry::from_row)?;
    let mut copies = copies.collect::<rusqlite::Result<Vec<_>>>()?;
    copies.retain(|e| Path::new(&e.path).exists());
    let same_server = copies.iter().position(|e| is_for(e, url, doc_id));
    Ok(copies.into_iter().nth(same_server.unwrap_or(0)))
}

/// Record the document at `file_path` in the global index as just seen,
/// keeping its `local_id` and flags, and its `doc_id` and `remote_url` unless
/// new ones are given: only for a remote that was just used, as it is then
/// known as one that works ([`consent::note_used`]).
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
    let config = config_at(&path);
    write_with(&mut state::open_with(&dir, warnings)?, &dir, |tx| {
        record(tx, &path, slug, doc_id, remote_url, config.as_ref()).map(|_| ())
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
    let config = config_at(&path);
    write(home_dir, |tx| {
        record(tx, &path, slug, doc_id, remote_url, config.as_ref())
    })
}

/// Upsert the documents the daemon was asked to open, all or none. Returns
/// the resulting entries, one per document in order.
pub(crate) fn register(docs: &[(PathBuf, String)]) -> Result<Vec<IndexEntry>> {
    register_in(&require_home()?, docs)
}

fn register_in(home_dir: &Path, docs: &[(PathBuf, String)]) -> Result<Vec<IndexEntry>> {
    let docs = docs
        .iter()
        .map(|(path, slug)| {
            let path = canonicalize_index_path(path)?;
            let config = config_at(&path);
            Ok((path, slug, config))
        })
        .collect::<Result<Vec<_>>>()?;
    write(home_dir, |tx| {
        docs.iter()
            .map(|(path, slug, config)| record(tx, path, slug, None, None, config.as_ref()))
            .collect()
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

/// The config of the document at `path`, if it can be read. Doesn't wait for
/// the store's lock.
fn config_at(path: &str) -> Option<Config> {
    let store = Store::open_for_file(Path::new(path)).ok()?;
    crate::catalog::read_config_now(&store)
}

/// [`upsert_row`] and [`note_remote`].
fn record(
    tx: &Transaction,
    path: &str,
    slug: &str,
    doc_id: Option<&str>,
    remote_url: Option<&str>,
    config: Option<&Config>,
) -> Result<IndexEntry> {
    let entry = upsert_row(tx, path, slug, doc_id, remote_url)?;
    if let (Some(doc_id), Some(url)) = (doc_id.filter(|id| !id.is_empty()), remote_url) {
        consent::note_used(tx, url, doc_id)?;
    }
    note_remote(tx, entry, config)
}

/// Note the remote that the document `entry` syncs with according to its
/// `config`, unless one of its remotes is noted already. Returns the entry as
/// it is then.
fn note_remote(tx: &Transaction, entry: IndexEntry, config: Option<&Config>) -> Result<IndexEntry> {
    let is_noted = |c: &Config| {
        let mut remotes = c.remotes.values();
        remotes.any(|r| is_for(&entry, &r.url, &r.doc_id))
    };
    let Some(target) = config.filter(|c| !is_noted(c)).and_then(SyncTarget::of) else {
        return Ok(entry);
    };
    tx.execute(
        "UPDATE documents SET doc_id = ?2, remote_url = ?3 WHERE local_id = ?1",
        (&entry.local_id, &target.doc_id, &target.url),
    )?;
    Ok(find(tx, "local_id", &entry.local_id)?.unwrap_or(entry))
}

/// Whether `entry` is noted as being for the document `doc_id` on the server
/// `url`.
fn is_for(entry: &IndexEntry, url: &str, doc_id: &str) -> bool {
    let noted = entry.remote_url.as_deref().unwrap_or_default();
    entry.doc_id.as_deref() == Some(doc_id)
        && noted.trim_end_matches('/') == url.trim_end_matches('/')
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

/// Forget that the document at `file_path` is `doc_id` on the server `url`, which
/// deleted it. [`upsert`] would keep that.
pub(crate) fn forget_remote(file_path: &Path, url: &str, doc_id: &str) -> Result<()> {
    let path = canonicalize_index_path(file_path)?;
    write_home(|tx| {
        let is_this = |e: &IndexEntry| {
            let noted = e.remote_url.as_deref().unwrap_or_default();
            e.doc_id.as_deref() == Some(doc_id) && crate::cli::same_server_url(noted, url)
        };
        if let Some(entry) = find(tx, "path", &path)?.filter(is_this) {
            tx.execute(
                "UPDATE documents SET doc_id = NULL, remote_url = NULL WHERE local_id = ?1",
                [&entry.local_id],
            )?;
        }
        Ok(())
    })
}

/// The entry whose `column`, a unique one, is `value`.
fn find(conn: &Connection, column: &str, value: &str) -> rusqlite::Result<Option<IndexEntry>> {
    let sql = format!("SELECT {COLUMNS} FROM documents WHERE {column} = ?1");
    conn.query_row(&sql, [value], IndexEntry::from_row)
        .optional()
}

/// Set whether background sync leaves the document in `store` alone, and
/// record it, which is how a running daemon learns of the change. For `verso
/// daemon exclude` and `include`, which work whether or not the daemon runs.
///
/// The document's config is what counts, as it moves with the document. The
/// flag in the index is for a document whose config doesn't say, such as one
/// that an older verso excluded.
pub(crate) fn exclude(store: &Store, excluded: bool) -> Result<()> {
    exclude_in(&require_home()?, store, excluded)
}

fn exclude_in(home_dir: &Path, store: &Store, excluded: bool) -> Result<()> {
    // Another change can't come between the config and the index.
    let _guard = store.lock()?;
    store.set_excluded(excluded)?;
    let path = canonicalize_index_path(&store.working_copy_path())?;
    let config = config_at(&path);
    write(home_dir, |tx| {
        let entry = record(tx, &path, &store.stem, None, None, config.as_ref())?;
        set_flag(tx, &entry.local_id, "excluded", excluded)?;
        Ok(())
    })
}

/// [`exclude`], for the document `local_id`. Returns whether there is one.
/// Fails if its store is missing.
pub(crate) fn set_excluded(local_id: &str, excluded: bool) -> Result<bool> {
    let home_dir = require_home()?;
    let Some(known) = find(&state::open(&home_dir)?, "local_id", local_id)? else {
        return Ok(false);
    };
    let store = Store::open_for_file(Path::new(&known.path))?;
    let _guard = store.lock()?;
    store.set_excluded(excluded)?;
    set_flag_in(&home_dir, local_id, "excluded", excluded)
}

/// Whether background sync leaves the document in `store`, with this `config`,
/// alone. `None` for a config that can't be read.
pub(crate) fn is_excluded(store: &Store, config: Option<&Config>) -> Result<bool> {
    if let Some(excluded) = config.and_then(|c| c.sync.excluded) {
        return Ok(excluded);
    }
    let Some(home_dir) = home::verso_home_dir().filter(|dir| state::exists(dir)) else {
        return Ok(false);
    };
    let path = canonicalize_index_path(&store.working_copy_path())?;
    let entry = find(&state::open_to_read(&home_dir)?, "path", &path)?;
    Ok(entry.is_some_and(|e| e.excluded))
}

/// The `local_id` of the document in `store`, if it is in the index.
pub(crate) fn local_id_of(store: &Store) -> Result<Option<String>> {
    let Some(home_dir) = home::verso_home_dir().filter(|dir| state::exists(dir)) else {
        return Ok(None);
    };
    let path = canonicalize_index_path(&store.working_copy_path())?;
    let entry = find(&state::open_to_read(&home_dir)?, "path", &path)?;
    Ok(entry.map(|e| e.local_id))
}

/// The entry of the document `local_id`, as it is now.
pub(crate) fn by_id(local_id: &str) -> Result<Option<IndexEntry>> {
    let conn = state::open_to_read(&require_home()?)?;
    Ok(find(&conn, "local_id", local_id)?)
}

/// Whether the document in `store` is archived, which stops background sync
/// too.
pub(crate) fn is_archived(store: &Store) -> Result<bool> {
    let Some(home_dir) = home::verso_home_dir().filter(|dir| state::exists(dir)) else {
        return Ok(false);
    };
    let path = canonicalize_index_path(&store.working_copy_path())?;
    let entry = find(&state::open_to_read(&home_dir)?, "path", &path)?;
    Ok(entry.is_some_and(|e| e.archived))
}

/// [`is_excluded`], for the document at `file_path`, as it is now.
pub(crate) fn is_path_excluded(file_path: &Path) -> Result<bool> {
    let store = Store::open_for_file(file_path)?;
    is_excluded(&store, Some(&store.read_config()?))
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

/// Record that the document `local_id`, whose files are no longer where the
/// index says, is now at `file_path`, keeping its ID and flags. Returns its new
/// entry, or `None` if there is no such document. Fails, changing nothing, if
/// there is no document at `file_path`, or it is in the index already.
///
/// `only_if_same`: also fail unless the document there has the remote that the
/// index has for this one, and is the user's own ([`is_users_own`]). For whoever
/// may not choose which files the daemon serves. The error is then always the
/// same, so it tells nothing about the path.
pub(crate) fn relocate(
    local_id: &str,
    file_path: &Path,
    only_if_same: bool,
) -> Result<Option<IndexEntry>> {
    relocate_in(&require_home()?, local_id, file_path, only_if_same)
}

/// [`relocate`], for the document whose files were at `old_path`.
pub(crate) fn relocate_from(old_path: &Path, file_path: &Path) -> Result<IndexEntry> {
    let home_dir = require_home()?;
    let conn = state::open(&home_dir)?;
    // As given first: a directory that was real when the document was recorded
    // may be a symlink now.
    let given = lexical_normalize(&std::path::absolute(old_path)?);
    let known = match find(&conn, "path", &given.to_string_lossy())? {
        None => find(&conn, "path", &canonicalize_old_path(&given))?,
        known => known,
    };
    drop(conn);
    known
        .map(|e| relocate_in(&home_dir, &e.local_id, file_path, false))
        .transpose()?
        .flatten()
        .with_context(|| format!("no document in the list was at {}", old_path.display()))
}

fn relocate_in(
    home_dir: &Path,
    local_id: &str,
    file_path: &Path,
    only_if_same: bool,
) -> Result<Option<IndexEntry>> {
    let find_missing = |conn: &Connection| -> Result<Option<IndexEntry>> {
        let known = find(conn, "local_id", local_id)?;
        if let Some(known) = &known {
            anyhow::ensure!(
                !is_on_disk(Path::new(&known.path)),
                "the document is still at {}",
                home::display_path(&known.path)
            );
        }
        Ok(known)
    };
    // Before looking at `file_path`: whoever may only do this for a missing
    // document must not learn about other files.
    let Some(known) = find_missing(&state::open(home_dir)?)? else {
        return Ok(None);
    };
    let found = match only_if_same {
        true if !is_users_own(file_path, home_dir) => Err(anyhow::anyhow!("not the user's own")),
        _ => document_at(file_path),
    };
    let ensure_allowed = |known: &IndexEntry| {
        let config = found.as_ref().ok().and_then(|(_, _, c)| c.as_ref());
        anyhow::ensure!(
            !only_if_same || config.is_some_and(|c| has_noted_remote(known, c)),
            "verso can't confirm from here that this document is now at {}\n  \
             hint: if it is, run `{}` in a terminal",
            home::display_path(&file_path.to_string_lossy()),
            crate::cli::verso_command(
                &["daemon", "relocate"],
                &[&known.path, &file_path.to_string_lossy()],
                cfg!(windows)
            )
        );
        Ok(())
    };
    ensure_allowed(&known)?;
    let (slug, path, config) = found.as_ref().map_err(|e| anyhow::anyhow!("{e:#}"))?;
    write(home_dir, |tx| {
        let Some(known) = find_missing(tx)? else {
            return Ok(None);
        };
        ensure_allowed(&known)?;
        let entries = read_entries(tx)?;
        let mut others = entries.iter().filter(|e| e.local_id != local_id);
        if let Some(other) = others.find(|e| is_same_document(&e.path, path)) {
            anyhow::bail!(
                "{} is already in the list, as another document\n  hint: forget that one first",
                home::display_path(&other.path)
            );
        }
        tx.execute(
            "UPDATE documents SET path = ?2, slug = ?3 WHERE local_id = ?1",
            (local_id, path, slug),
        )?;
        let moved = IndexEntry {
            path: path.clone(),
            slug: slug.clone(),
            ..known
        };
        note_remote(tx, moved, config.as_ref()).map(Some)
    })
}

/// [`canonicalize_index_path`], for a normalized path whose directory may be
/// gone too.
fn canonicalize_old_path(path: &Path) -> String {
    let found = path.ancestors().skip(1).find_map(|dir| {
        let canonical = std::fs::canonicalize(dir).ok()?;
        Some(canonical.join(path.strip_prefix(dir).ok()?))
    });
    let path = found.unwrap_or_else(|| path.to_path_buf());
    path.to_string_lossy().into_owned()
}

/// Whether the document at `file_path` can only have been put there by the user
/// whose state directory is `home_dir`, and doesn't lead to files elsewhere. The
/// config of any other may claim to be a document that it isn't.
fn is_users_own(file_path: &Path, home_dir: &Path) -> bool {
    // On Windows, only looking at `\\host\share` would contact that host.
    let is_local = match file_path.components().next() {
        Some(Component::Prefix(p)) => matches!(p.kind(), std::path::Prefix::Disk(_)),
        _ => true,
    };
    if !is_local {
        return false;
    }
    let Ok(store) = Store::open_for_file(file_path) else {
        return false;
    };
    let file = store.working_copy_path();
    let is_own = |meta: std::io::Result<std::fs::Metadata>| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let user = std::fs::metadata(home_dir).map(|m| m.uid());
            meta.is_ok_and(|m| !m.is_symlink() && user.is_ok_and(|u| u == m.uid()))
        }
        #[cfg(not(unix))]
        {
            let _ = home_dir;
            meta.is_ok_and(|m| !m.is_symlink())
        }
    };
    // Whoever owns the directory can replace what is in it later.
    let dir = file.parent().map(std::fs::metadata);
    is_own(std::fs::symlink_metadata(&file))
        && is_own(std::fs::symlink_metadata(store.verso_dir()))
        && dir.is_some_and(is_own)
}

/// The slug, canonical path and config of the document at `file_path`.
fn document_at(file_path: &Path) -> Result<(String, String, Option<Config>)> {
    let store = Store::open_for_file(file_path)?;
    ensure_working_copy(&store)?;
    let path = canonicalize_index_path(&store.working_copy_path())?;
    let config = crate::catalog::read_config_now(&store);
    Ok((store.stem, path, config))
}

/// Fail unless the working copy of `store` is a file: a store can outlive it,
/// and reading a named pipe would never end.
pub(crate) fn ensure_working_copy(store: &Store) -> Result<()> {
    let path = store.working_copy_path();
    let meta = std::fs::metadata(&path);
    let meta = meta.with_context(|| format!("file not found: {}", path.display()))?;
    anyhow::ensure!(meta.is_file(), "not a regular file: {}", path.display());
    Ok(())
}

/// Whether the remote noted for `entry` is one of those in `config`. The server
/// chose its `doc_id`, so if the config can be trusted, that is the same
/// document.
fn has_noted_remote(entry: &IndexEntry, config: &Config) -> bool {
    let mut remotes = config.remotes.values();
    remotes.any(|r| !r.url.is_empty() && !r.doc_id.is_empty() && is_for(entry, &r.url, &r.doc_id))
}

/// Whether the files of `entry` are those of `store`.
pub(crate) fn is_at(entry: &IndexEntry, store: &Store) -> Result<bool> {
    let path = store.working_copy_path();
    // The entry's path too: a directory on it may have become a symlink.
    Ok(Path::new(&entry.path) == path
        || is_same_document(
            &canonical_entry_path(&entry.path),
            &canonicalize_index_path(&path)?,
        ))
}

/// Whether two canonical paths lead to the same document. On a disk that
/// ignores case, they can differ in the case of the file name.
pub(crate) fn is_same_document(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if a.to_lowercase() != b.to_lowercase() {
        return false;
    }
    let store_dir = |path: &str| {
        let store = Store::open_for_file(Path::new(path)).ok()?;
        std::fs::metadata(store.verso_dir()).ok()
    };
    let (Some(a), Some(b)) = (store_dir(a), store_dir(b)) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (a.dev(), a.ino()) == (b.dev(), b.ino())
    }
    // Elsewhere, disks that tell case apart are rare.
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        true
    }
}

/// Whether the document at `path` has both its file and its store.
pub(crate) fn is_on_disk(path: &Path) -> bool {
    Store::open_for_file(path).is_ok_and(|s| s.working_copy_path().exists())
}

/// Remove the document `local_id` from the index. Its files are left alone,
/// and the next command that writes to it adds it again, with a new ID.
/// Returns whether it was there.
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
pub(crate) fn set_pinned(local_id: &str, pinned: bool) -> Result<bool> {
    set_flag_in(&require_home()?, local_id, "pinned", pinned)
}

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

        /// [`Self::doc`], with a store.
        fn stored(&self, name: &str) -> PathBuf {
            let path = self.doc(name);
            Store::init(path.parent().unwrap(), name.trim_end_matches(".md")).unwrap();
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
            pinned: true,
            archived: true,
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
        assert!(
            find_local_copy_in(&env.home(), "https://a.example", "d", &mut Vec::new())
                .unwrap()
                .is_none()
        );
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
            let found = find_local_copy_in(&env.home(), URL, doc_id, &mut Vec::new()).unwrap();
            found.map(|e| {
                let name = Path::new(&e.path).file_name().unwrap();
                name.to_str().unwrap().to_string()
            })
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
    fn test_the_noted_remote_follows_the_config() {
        let env = Env::new();
        let doc = env.doc("a.md");
        let store = Store::init(doc.parent().unwrap(), "a").unwrap();
        let noted = |doc_id: Option<&str>| {
            let url = doc_id.map(|_| "https://a.example");
            let entry = upsert_in(&env.home(), &doc, "a", doc_id, url).unwrap();
            entry.doc_id
        };
        let configure = |remotes: &[(&str, &str)]| {
            let mut config = store.read_config().unwrap();
            let remote = |(name, doc_id): &(&str, &str)| {
                let remote = verso_core::store::RemoteConfig {
                    url: "https://a.example/".into(),
                    doc_id: doc_id.to_string(),
                    ..Default::default()
                };
                (name.to_string(), remote)
            };
            config.remotes = remotes.iter().map(remote).collect();
            store.write_config(&config).unwrap();
        };
        assert_eq!(noted(None), None);
        configure(&[("origin", "d1")]);
        assert_eq!(noted(None).as_deref(), Some("d1"));
        configure(&[("origin", "d2"), ("backup", "d3")]);
        assert_eq!(noted(None).as_deref(), Some("d2"), "d1 is gone");
        assert_eq!(noted(Some("d3")).as_deref(), Some("d3"), "as given");
        assert_eq!(noted(None).as_deref(), Some("d3"));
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
    fn test_read_unarchived_leaves_out_archived_documents() {
        let env = Env::new();
        assert_eq!(read_unarchived_in(&env.home()).unwrap(), []);
        let (archived, kept) = (env.add(&env.doc("a.md")), env.add(&env.doc("b.md")));
        set_flag_in(&env.home(), &archived.local_id, "archived", true).unwrap();
        assert_eq!(read_unarchived_in(&env.home()).unwrap(), [kept]);
        assert_eq!(read_index_in(&env.home()).unwrap().len(), 2);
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
    fn test_excluding_a_document_records_it() {
        let env = Env::new();
        let doc = env.doc("a.md");
        let store = Store::init(doc.parent().unwrap(), "a").unwrap();
        let configured = || store.read_config().unwrap().sync.excluded;
        exclude_in(&env.home(), &store, true).unwrap();
        assert_eq!(configured(), Some(true));
        // Writing to it later doesn't include it again.
        let entry = env.add(&doc);
        assert!(entry.excluded && entry.last_opened.is_none());
        mark_opened_in(&env.home(), &entry.local_id).unwrap();
        assert!(read_index_in(&env.home()).unwrap()[0].last_opened.is_some());
        exclude_in(&env.home(), &store, false).unwrap();
        assert_eq!(configured(), Some(false));
        assert!(!env.flags(&entry.local_id).1);
    }

    #[test]
    fn test_relocate_keeps_the_id_and_flags() {
        let env = Env::new();
        let old = env.doc("old.md");
        let entry = upsert_in(&env.home(), &old, "old", Some("d"), None).unwrap();
        for flag in ["pinned", "archived"] {
            set_flag_in(&env.home(), &entry.local_id, flag, true).unwrap();
        }
        let new = env.stored("new.md");
        std::fs::remove_file(&old).unwrap();

        let moved = relocate_in(&env.home(), &entry.local_id, &new, false).unwrap();
        let expected = IndexEntry {
            path: new.to_string_lossy().into_owned(),
            slug: "new".into(),
            pinned: true,
            archived: true,
            ..entry
        };
        assert_eq!(moved, Some(expected.clone()));
        assert_eq!(read_index_in(&env.home()).unwrap(), [expected]);
        assert_eq!(
            relocate_in(&env.home(), "unknown", &new, false).unwrap(),
            None
        );
        let nowhere = Path::new("/nowhere/x.md");
        let unknown = relocate_in(&env.home(), "unknown", nowhere, false).unwrap();
        assert_eq!(unknown, None, "without telling about the path");
    }

    #[test]
    fn test_relocate_refuses_what_is_no_free_document() {
        let env = Env::new();
        let old = env.stored("old.md");
        let entry = env.add(&old);
        let refused = |path: &Path| {
            let result = relocate_in(&env.home(), &entry.local_id, path, false);
            let error = format!("{:#}", result.unwrap_err());
            let unchanged = read_index_in(&env.home()).unwrap();
            assert!(unchanged.iter().any(|e| e.path == entry.path), "{error}");
            error
        };
        let new = env.stored("new.md");
        let error = refused(&new);
        assert!(error.contains("still at"), "{error}");

        std::fs::remove_file(&old).unwrap();
        let error = refused(&env.doc("plain.md"));
        assert!(error.contains("no store found"), "{error}");
        let error = refused(new.parent().unwrap());
        assert!(error.contains("expected a .md file"), "{error}");
        let empty = env.stored("empty.md");
        std::fs::remove_file(&empty).unwrap();
        let error = refused(&empty);
        assert!(error.contains("file not found"), "{error}");
        // Nor what can't be read like a file.
        std::fs::create_dir(&empty).unwrap();
        let error = refused(&empty);
        assert!(error.contains("not a regular file"), "{error}");
        #[cfg(unix)]
        {
            std::fs::remove_dir(&empty).unwrap();
            let made = std::process::Command::new("mkfifo").arg(&empty).status();
            assert!(made.unwrap().success());
            let error = refused(&empty);
            assert!(error.contains("not a regular file"), "{error}");
        }
        let other = env.add(&new);
        // Another spelling of its path.
        let error = refused(&new.parent().unwrap().join("./new.md"));
        assert!(error.contains("already in the list"), "{error}");
        // On a disk that ignores case, this is the same file.
        let other_case = new.with_file_name("NEW.md");
        if other_case.exists() {
            let error = refused(&other_case);
            assert!(error.contains("already in the list"), "{error}");
        }
        assert!(read_index_in(&env.home()).unwrap().contains(&other));
    }

    #[cfg(unix)]
    #[test]
    fn test_a_directory_that_became_a_symlink_is_no_relocation() {
        let env = Env::new();
        let root = std::fs::canonicalize(env.tmp.path()).unwrap();
        let (before, after) = (root.join("notes"), root.join("synced"));
        std::fs::create_dir(&before).unwrap();
        let doc = env.doc("notes/a.md");
        Store::init(&before, "a").unwrap();
        let entry = env.add(&doc);
        std::fs::rename(&before, &after).unwrap();
        std::os::unix::fs::symlink(&after, &before).unwrap();
        for dir in [&before, &after] {
            let store = Store::open_for_file(&dir.join("a.md")).unwrap();
            assert!(is_at(&entry, &store).unwrap());
        }
        let other = Store::open_for_file(&env.stored("b.md")).unwrap();
        assert!(!is_at(&entry, &other).unwrap());

        // The old path as an error shows it, which is the one in the index.
        let home = home::verso_home_dir().unwrap();
        let entry = upsert_in(&home, &before.join("a.md"), "a", None, None).unwrap();
        let sql = "UPDATE documents SET path = ?2 WHERE local_id = ?1";
        let conn = state::open(&home).unwrap();
        conn.execute(sql, (&entry.local_id, doc.to_str().unwrap()))
            .unwrap();
        std::fs::remove_file(after.join("a.md")).unwrap();
        let moved = relocate_from(&doc, &root.join("b.md")).unwrap();
        assert_eq!(moved.local_id, entry.local_id);
    }

    #[test]
    fn test_relocating_only_the_same_document() {
        let env = Env::new();
        let shared = |name: &str, url: &str, doc_id: &str| {
            let path = env.stored(name);
            let store = Store::open_for_file(&path).unwrap();
            let mut config = store.read_config().unwrap();
            let remote = verso_core::store::RemoteConfig {
                url: url.into(),
                doc_id: doc_id.into(),
                ..Default::default()
            };
            config.remotes.insert("origin".into(), remote);
            store.write_config(&config).unwrap();
            path
        };
        let missing = |path: PathBuf| {
            let entry = env.add(&path);
            std::fs::remove_file(path).unwrap();
            entry
        };
        let relocate = |entry: &IndexEntry, path: &Path| {
            relocate_in(&env.home(), &entry.local_id, path, true).map(|e| e.unwrap().path)
        };
        let known = missing(shared("known.md", "https://one", "d1"));
        let local = missing(env.stored("local.md"));
        let half = missing(shared("half.md", "https://one", ""));
        let same = shared("same.md", "https://one/", "d1");
        let others = [
            shared("other.md", "https://one", "d2"),
            shared("other-server.md", "https://two", "d1"),
            shared("other-half.md", "https://one", ""),
            env.stored("unshared.md"),
            env.doc("plain.md"),
            PathBuf::from("/nowhere/x.md"),
        ];
        // Nothing to compare: not even what looks the same is accepted.
        let tries = others
            .iter()
            .flat_map(|o| [(&known, o), (&local, o), (&half, o)]);
        for (entry, path) in tries.chain([(&local, &same), (&half, &same)]) {
            let error = relocate(entry, path).unwrap_err().to_string();
            let command = crate::cli::verso_command(
                &["daemon", "relocate"],
                &[&entry.path, path.to_str().unwrap()],
                cfg!(windows),
            );
            let shown = home::display_path(path.to_str().unwrap());
            let expected = format!(
                "verso can't confirm from here that this document is now at {shown}\n  \
                 hint: if it is, run `{command}` in a terminal"
            );
            assert_eq!(error, expected, "tells nothing about the path");
            let now = find(
                &state::open(&env.home()).unwrap(),
                "local_id",
                &entry.local_id,
            );
            assert_eq!(now.unwrap().as_ref(), Some(entry));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // Made to look the same, but it leads to another file, now or later.
            let planted = shared("planted.md", "https://one", "d1");
            std::fs::remove_file(&planted).unwrap();
            symlink(env.doc("private.md"), &planted).unwrap();
            let error = relocate(&known, &planted).unwrap_err().to_string();
            assert!(error.contains("can't confirm from here"), "{error}");
            std::fs::remove_file(&planted).unwrap();
            std::fs::write(&planted, "# Doc\n").unwrap();
            let store = planted.with_file_name(".verso.planted");
            std::fs::rename(&store, planted.with_file_name("store")).unwrap();
            symlink(planted.with_file_name("store"), &store).unwrap();
            let error = relocate(&known, &planted).unwrap_err().to_string();
            assert!(error.contains("can't confirm from here"), "{error}");
        }
        assert_eq!(relocate(&known, &same).unwrap(), same.to_str().unwrap());
    }

    #[test]
    fn test_relocate_notes_the_remote_of_the_document_there() {
        let env = Env::new();
        let old = env.doc("old.md");
        let id = upsert_in(&env.home(), &old, "old", Some("d1"), Some("https://one"))
            .unwrap()
            .local_id;
        std::fs::remove_file(&old).unwrap();
        let new = env.stored("new.md");
        let store = Store::open_for_file(&new).unwrap();
        let mut config = store.read_config().unwrap();
        let remote = verso_core::store::RemoteConfig {
            url: "https://two".into(),
            doc_id: "d2".into(),
            ..Default::default()
        };
        config.remotes.insert("origin".into(), remote);
        store.write_config(&config).unwrap();
        let moved = relocate_in(&env.home(), &id, &new, false).unwrap().unwrap();
        assert_eq!(moved.doc_id.as_deref(), Some("d2"));
        assert_eq!(moved.remote_url.as_deref(), Some("https://two"));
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
