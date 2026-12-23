//! `state.db`, the SQLite database in the state directory: opening it, its
//! schema, and the one-time import of the `index.jsonl` it replaced. The
//! queries are in [`crate::index`].

use anyhow::{bail, Context, Result};
use rusqlite::{Connection, ErrorCode, OpenFlags, TransactionBehavior};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::{home, index};

pub(crate) const DB_FILE: &str = "state.db";
pub(crate) const WAL_FILE: &str = "state.db-wal";
/// Used instead of the write-ahead log where that doesn't work.
const JOURNAL_FILE: &str = "state.db-journal";
const LEGACY_FILE: &str = "index.jsonl";

const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

/// Each brings the schema from the version of its position to the next.
/// `PRAGMA user_version` counts the ones applied.
const MIGRATIONS: &[&str] = &[
    "
CREATE TABLE documents (
    local_id             TEXT PRIMARY KEY,
    path                 TEXT NOT NULL UNIQUE,
    slug                 TEXT NOT NULL,
    doc_id               TEXT,              -- not unique: two copies can share one
    remote_url           TEXT,
    pinned               INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    excluded             INTEGER NOT NULL DEFAULT 0 CHECK (excluded IN (0, 1)),
    archived             INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0, 1)),
    last_seen            TEXT NOT NULL,
    last_opened          TEXT,
    last_local_commit    TEXT,
    last_remote_activity TEXT
);
CREATE INDEX idx_documents_doc_id    ON documents(doc_id) WHERE doc_id IS NOT NULL;
CREATE INDEX idx_documents_last_seen ON documents(last_seen DESC);
",
    // See `crate::consent`.
    "
CREATE TABLE remotes (
    url        TEXT NOT NULL,              -- without a slash at the end
    doc_id     TEXT NOT NULL,
    is_set_up  INTEGER NOT NULL DEFAULT 0 CHECK (is_set_up IN (0, 1)),
    may_upload INTEGER CHECK (may_upload IN (0, 1)),  -- NULL until decided
    PRIMARY KEY (url, doc_id)
) WITHOUT ROWID;
",
];

/// Commands on this machine have used the remotes of the documents that are in
/// the index by the time it gets a `remotes` table. The user hasn't agreed to
/// background uploads yet.
const ADD_KNOWN_REMOTES: &str = "
INSERT OR IGNORE INTO remotes (url, doc_id, is_set_up)
SELECT rtrim(remote_url, '/'), doc_id, 1 FROM documents
WHERE remote_url <> '' AND doc_id <> '';
";
/// The schema version that has `remotes`.
const REMOTES_VERSION: usize = 2;

/// Whether there is anything to read: a database, or an index to import.
pub(crate) fn exists(home_dir: &Path) -> bool {
    // In this order: the index is only renamed once the database is there.
    home_dir.join(LEGACY_FILE).exists() || home_dir.join(DB_FILE).exists()
}

/// Open the database, creating it (and the state directory) if needed.
/// Warnings are printed.
pub(crate) fn open(home_dir: &Path) -> Result<Connection> {
    print_warnings(|warnings| open_with(home_dir, warnings))
}

/// [`open`], adding warnings to `warnings` for the caller to show, even if it
/// fails. They are given only once per database.
pub(crate) fn open_with(home_dir: &Path, warnings: &mut Vec<String>) -> Result<Connection> {
    home::create_state_dir(home_dir)
        .with_context(|| format!("failed to create {}", home_dir.display()))?;
    create_file(home_dir)?;
    let mut conn = Some(connect(home_dir)?);
    prepare(&mut conn, home_dir, warnings)?;
    conn.context("not connected")
}

/// Run `f`, and print the warnings it adds.
pub(crate) fn print_warnings<T>(f: impl FnOnce(&mut Vec<String>) -> T) -> T {
    let mut warnings = Vec::new();
    let result = f(&mut warnings);
    for warning in warnings {
        eprintln!("warning: {warning}");
    }
    result
}

/// [`open`], for a command that only reads, which works even where nothing
/// can be written (a sandbox, or a read-only mount). Warnings are printed.
pub(crate) fn open_to_read(home_dir: &Path) -> Result<Connection> {
    print_warnings(|warnings| open_to_read_with(home_dir, warnings))
}

/// [`open_to_read`], adding warnings to `warnings` as [`open_with`] does.
pub(crate) fn open_to_read_with(home_dir: &Path, warnings: &mut Vec<String>) -> Result<Connection> {
    let error = match open_with(home_dir, warnings) {
        Err(e) if is_write_failure(&e) => e,
        result => return result,
    };
    let path = home_dir.join(DB_FILE);
    if !path.exists() {
        // Not imported yet, and it can't be.
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(&MIGRATIONS.concat())?;
        import_legacy_index(&conn, home_dir)?;
        conn.execute_batch(ADD_KNOWN_REMOTES)?;
        return Ok(conn);
    }
    // `immutable`, below, ignores both: commits that are only in the log, and
    // the original of what an interrupted write has changed.
    if [WAL_FILE, JOURNAL_FILE]
        .iter()
        .any(|f| home_dir.join(f).exists())
    {
        return Err(error);
    }
    // `immutable` does without the files WAL would create.
    let path = path.to_string_lossy();
    let path = percent_encoding::utf8_percent_encode(&path, percent_encoding::NON_ALPHANUMERIC);
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    let conn = Connection::open_with_flags(format!("file:{path}?immutable=1"), flags)?;
    let version = user_version(&conn).with_context(|| describe(home_dir))?;
    check_version(version, home_dir)?;
    if version < MIGRATIONS.len() {
        return Err(error);
    }
    Ok(conn)
}

/// Whether an error can come from not being allowed to write.
fn is_write_failure(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind::{PermissionDenied, ReadOnlyFilesystem};
    error.chain().any(|e| {
        let sqlite = e.downcast_ref::<rusqlite::Error>();
        let io = e.downcast_ref::<std::io::Error>();
        sqlite
            .and_then(|e| e.sqlite_error_code())
            .is_some_and(|c| matches!(c, ErrorCode::ReadOnly | ErrorCode::CannotOpen))
            || io.is_some_and(|e| matches!(e.kind(), PermissionDenied | ReadOnlyFilesystem))
    })
}

/// Create an empty `state.db` that only the user can read, unless there is
/// one. SQLite gives its `-wal` and `-shm` files the same permissions.
fn create_file(home_dir: &Path) -> Result<()> {
    // Closing a file drops this process's locks on it, including those of
    // SQLite connections, so no thread may connect until this has closed it.
    static CREATING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = CREATING.lock().unwrap_or_else(|e| e.into_inner());
    let path = home_dir.join(DB_FILE);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    match options.open(&path) {
        Ok(_file) => {
            // Root running verso on a user's state directory must not lock
            // the user out of it.
            #[cfg(unix)]
            if let (Ok(dir), Ok(file)) = (std::fs::metadata(home_dir), _file.metadata()) {
                use std::os::unix::fs::{fchown, MetadataExt};
                if dir.uid() != file.uid() {
                    let _ = fchown(&_file, Some(dir.uid()), Some(dir.gid()));
                }
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e).with_context(|| format!("failed to create {}", path.display())),
    }
}

fn connect(home_dir: &Path) -> Result<Connection> {
    let path = home_dir.join(DB_FILE);
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&path, flags)
        .with_context(|| format!("failed to open {}", path.display()))?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    Ok(conn)
}

/// Make a new connection ready for use, migrating the database if it's older
/// than this version of verso. This can take reconnecting, and leaves `None`
/// if that fails.
fn prepare(
    slot: &mut Option<Connection>,
    home_dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let conn = slot.as_ref().context("not connected")?;
    let version = match user_version(conn) {
        // The database is in WAL mode, but on a file system that can't do it.
        Err(e) if is_wal_failure(&e) => {
            use_rollback_journal(slot, home_dir, &e.to_string(), warnings)?;
            user_version(slot.as_ref().context("not connected")?)
        }
        version => version,
    }
    .with_context(|| describe(home_dir))?;
    check_version(version, home_dir)?;
    if version == 0 {
        // Only for a new database. The mode is stored in it, so one that had
        // to do without WAL isn't tried again (and warned of) every time.
        use_wal(slot, home_dir, warnings)?;
    }
    let conn = slot.as_mut().context("not connected")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", true)?;
    if version < MIGRATIONS.len() {
        migrate(conn, home_dir).with_context(|| describe(home_dir))?;
    }
    Ok(())
}

fn describe(home_dir: &Path) -> String {
    format!("failed to read {}", home_dir.join(DB_FILE).display())
}

pub(crate) fn user_version(conn: &Connection) -> rusqlite::Result<usize> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    // Never negative, unless something else wrote it: then as good as newer.
    Ok(usize::try_from(version).unwrap_or(usize::MAX))
}

pub(crate) fn check_version(version: usize, home_dir: &Path) -> Result<()> {
    if version > MIGRATIONS.len() {
        bail!(
            "{} was written by a newer version of verso (its schema version is {version}, \
             and this verso supports up to {}); update verso to use it",
            home_dir.join(DB_FILE).display(),
            MIGRATIONS.len()
        );
    }
    Ok(())
}

fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

/// Whether an error can come from a file system without the shared memory or
/// locks that WAL needs.
fn is_wal_failure(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(
            ErrorCode::SystemIoFailure
                | ErrorCode::CannotOpen
                | ErrorCode::FileLockingProtocolFailed
        )
    )
}

/// Run `f` again while the database is locked. SQLite doesn't wait by itself
/// where a change of journal mode finds other connections.
fn retry_busy<T>(mut f: impl FnMut() -> rusqlite::Result<T>) -> rusqlite::Result<T> {
    let started = Instant::now();
    loop {
        match f() {
            Err(e) if is_busy(&e) && started.elapsed() < BUSY_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

fn set_journal_mode(conn: &Connection, mode: &str) -> rusqlite::Result<String> {
    let sql = format!("PRAGMA journal_mode = {mode}");
    retry_busy(|| conn.query_row(&sql, [], |row| row.get(0)))
}

/// Switch to WAL, or if that doesn't work here, to a rollback journal.
fn use_wal(
    slot: &mut Option<Connection>,
    home_dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let conn = slot.as_ref().context("not connected")?;
    let set = set_journal_mode(conn, "WAL").and_then(|mode| {
        // On some file systems only using it fails.
        user_version(conn)?;
        Ok(mode)
    });
    match set {
        Ok(mode) if mode == "wal" => Ok(()),
        // SQLite knew that it can't, and left the mode as it was.
        Ok(_) => {
            warnings.push(rollback_journal_warning("not supported"));
            Ok(())
        }
        Err(e) if is_wal_failure(&e) => {
            use_rollback_journal(slot, home_dir, &e.to_string(), warnings)
        }
        Err(e) => Err(e).context("failed to set up the database"),
    }
}

/// Change a database in WAL mode, which the connection failed to use, to a
/// rollback journal, and connect again.
fn use_rollback_journal(
    slot: &mut Option<Connection>,
    home_dir: &Path,
    why: &str,
    warnings: &mut Vec<String>,
) -> Result<()> {
    // Closed first: it still holds a lock.
    *slot = None;
    let convert = || -> Result<()> {
        // With exclusive access, from the start, WAL needs no shared memory.
        let exclusive = connect(home_dir)?;
        exclusive.query_row("PRAGMA locking_mode = EXCLUSIVE", [], |_| Ok(()))?;
        // A newer verso's database is to be left as it is.
        check_version(retry_busy(|| user_version(&exclusive))?, home_dir)?;
        set_journal_mode(&exclusive, "DELETE")?;
        Ok(())
    };
    convert()
        .with_context(|| format!("can't use write-ahead logging ({why}), or do without it"))?;
    *slot = Some(connect(home_dir)?);
    warnings.push(rollback_journal_warning(why));
    Ok(())
}

fn rollback_journal_warning(why: &str) -> String {
    format!(
        "{DB_FILE} can't use write-ahead logging here ({why}); \
         using a slower rollback journal"
    )
}

fn migrate(conn: &mut Connection, home_dir: &Path) -> Result<()> {
    // An older verso may still be running. It holds this while it adds a line,
    // which must not happen between the import and the rename. The import is
    // the only one there will be, so without the lock it has to wait.
    let legacy = home_dir.join(LEGACY_FILE);
    let lock_path = home_dir.join("index.lock");
    let to_import = user_version(conn)? == 0 && (legacy.exists() || lock_path.exists());
    let legacy_lock = to_import
        .then(|| verso_core::store::lock_file(&lock_path))
        .transpose()
        .with_context(|| format!("failed to lock {}", lock_path.display()))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Another process may have migrated it while this one waited.
    let version = user_version(&tx)?;
    check_version(version, home_dir)?;
    for sql in &MIGRATIONS[version..] {
        tx.execute_batch(sql)?;
    }
    let imported = version == 0 && import_legacy_index(&tx, home_dir)?;
    if version < REMOTES_VERSION {
        tx.execute_batch(ADD_KNOWN_REMOTES)?;
    }
    tx.pragma_update(None, "user_version", MIGRATIONS.len() as i64)?;
    tx.commit()?;
    if imported {
        // If this fails the file is just left over: it's never read again.
        let _ = std::fs::rename(&legacy, unused_backup_path(home_dir));
    }
    // Also if another process did the import: locking may have made a new file.
    if let Some(lock) = legacy_lock {
        drop(lock);
        let _ = std::fs::remove_file(lock_path);
    }
    Ok(())
}

/// Where to keep an imported `index.jsonl`: not over the one from an earlier
/// import, which may be the only copy of what `state.db` held before someone
/// deleted it.
fn unused_backup_path(home_dir: &Path) -> std::path::PathBuf {
    let first = home_dir.join("index.jsonl.migrated");
    let numbered = (1..).map(|n| home_dir.join(format!("index.jsonl.migrated.{n}")));
    std::iter::once(first.clone())
        .chain(numbered)
        .find(|path| !path.exists())
        .unwrap_or(first)
}

// ---------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------

/// A line of `index.jsonl`.
#[derive(Debug, Clone, serde::Deserialize)]
struct LegacyEntry {
    path: String,
    slug: String,
    last_seen: String,
    #[serde(default)]
    local_id: Option<String>,
    doc_id: Option<String>,
    remote_url: Option<String>,
}

/// Copy `index.jsonl` into the new, empty `documents`. Returns whether there
/// was one.
fn import_legacy_index(conn: &Connection, home_dir: &Path) -> Result<bool> {
    let path = home_dir.join(LEGACY_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("failed to read {}", path.display())),
    };
    let mut entries = parse_legacy_index(&String::from_utf8_lossy(&bytes));
    // Two documents share an ID only if the file was edited by hand. The one
    // the daemon showed for it keeps it: one on disk, then the latest.
    entries.sort_by_cached_key(|e| {
        std::cmp::Reverse((Path::new(&e.path).exists(), e.last_seen.clone()))
    });
    let mut used = HashSet::new();
    for entry in &mut entries {
        entry.local_id = entry
            .local_id
            .take()
            .filter(|id| !id.is_empty() && used.insert(id.clone()));
    }
    let mut insert = conn.prepare(
        "INSERT INTO documents (local_id, path, slug, doc_id, remote_url, last_seen)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    for entry in entries {
        let local_id = entry.local_id.unwrap_or_else(|| loop {
            let id = index::random_local_id();
            if used.insert(id.clone()) {
                break id;
            }
        });
        insert.execute((
            local_id,
            entry.path,
            entry.slug,
            entry.doc_id,
            entry.remote_url,
            entry.last_seen,
        ))?;
    }
    Ok(true)
}

/// The document each path's lines describe, by canonical path. The last line
/// counts, but one without a `local_id` (from a CLI that predates them),
/// `doc_id` or `remote_url` keeps what an earlier line gave.
fn parse_legacy_index(content: &str) -> Vec<LegacyEntry> {
    let mut by_path: HashMap<String, LegacyEntry> = HashMap::new();
    // The file can hold thousands of lines for one path.
    let mut canonical: HashMap<String, String> = HashMap::new();
    for line in content.lines() {
        // Skips malformed lines, such as one a crash cut short.
        let Ok(mut entry) = serde_json::from_str::<LegacyEntry>(line) else {
            continue;
        };
        entry.path = canonical
            .entry(entry.path)
            .or_insert_with_key(|path| index::canonical_entry_path(path))
            .clone();
        entry.local_id = entry.local_id.filter(|id| !id.is_empty());
        if let Some(prev) = by_path.remove(&entry.path) {
            entry.local_id = entry.local_id.or(prev.local_id);
            entry.doc_id = entry.doc_id.or(prev.doc_id);
            entry.remote_url = entry.remote_url.or(prev.remote_url);
        }
        by_path.insert(entry.path.clone(), entry);
    }
    by_path.into_values().collect()
}

// ---------------------------------------------------------------------------
// Noticing changes
// ---------------------------------------------------------------------------

/// Identifies a state of the database: which connection saw it, and its
/// `PRAGMA data_version`, which changes when any other connection, of this
/// process or another, commits.
pub(crate) type Stamp = (u64, i64);

/// A connection the daemon keeps open to notice changes.
///
/// It also has to stay open. Opening and closing the only connection creates
/// and deletes `state.db-wal`, and the daemon, which watches that file, would
/// take its own reads for changes and never stop reading.
#[derive(Default)]
pub(crate) struct Monitor {
    current: Option<Monitored>,
    /// How many connections there have been.
    count: u64,
    /// When and why there last was no usable connection.
    failed: Option<(Instant, String)>,
}

/// How long the monitor waits to connect again after it had to give up its
/// connection. Trying also changes files that are watched, so without this one
/// failure would lead straight to the next.
const RECONNECT_INTERVAL: Duration = Duration::from_secs(10);

struct Monitored {
    /// `None` only if [`prepare`] lost it.
    conn: Option<Connection>,
    file: FileId,
    /// Whether [`prepare`] has succeeded. When it fails the connection is
    /// kept all the same, for the reason above.
    ready: bool,
}

impl Monitor {
    /// The database's current stamp, and a connection to read it with. Take
    /// the stamp to be that of a read that follows, so that a commit in
    /// between counts as a change.
    pub(crate) fn check(&mut self, home_dir: &Path) -> Result<(Stamp, &Connection)> {
        // The file may have been deleted or replaced since.
        let unusable = |m: &Monitored| m.conn.is_none() || file_id(home_dir).ok() != Some(m.file);
        if self.current.as_ref().is_none_or(unusable) {
            if let Some((at, why)) = &self.failed {
                if at.elapsed() < RECONNECT_INTERVAL {
                    bail!("{why}");
                }
            }
            // Closed first, so SQLite never has both files open.
            self.current = None;
            home::create_state_dir(home_dir)
                .with_context(|| format!("failed to create {}", home_dir.display()))?;
            create_file(home_dir)?;
            // Before connecting: if it is replaced in between, that shows up
            // next time.
            let file = file_id(home_dir)?;
            self.count += 1;
            self.current = Some(Monitored {
                conn: Some(connect(home_dir)?),
                file,
                ready: false,
            });
        }
        let current = self.current.as_mut().expect("just connected");
        if !current.ready {
            if let Err(e) = print_warnings(|w| prepare(&mut current.conn, home_dir, w)) {
                if current.conn.is_none() {
                    self.failed = Some((Instant::now(), format!("{e:#}")));
                }
                return Err(e);
            }
            current.ready = true;
            self.failed = None;
        }
        let conn = current.conn.as_ref().context("not connected")?;
        // A newer verso may have migrated it since.
        check_version(user_version(conn)?, home_dir)?;
        let version = conn.query_row("PRAGMA data_version", [], |row| row.get(0))?;
        Ok(((self.count, version), conn))
    }
}

#[cfg(unix)]
type FileId = (u64, u64);
/// Windows doesn't let anyone delete or replace a file SQLite has open.
#[cfg(not(unix))]
type FileId = ();

fn file_id(home_dir: &Path) -> std::io::Result<FileId> {
    let _meta = std::fs::metadata(home_dir.join(DB_FILE))?;
    #[cfg(unix)]
    return Ok((
        std::os::unix::fs::MetadataExt::dev(&_meta),
        std::os::unix::fs::MetadataExt::ino(&_meta),
    ));
    #[cfg(not(unix))]
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Env {
        tmp: tempfile::TempDir,
        root: PathBuf,
    }

    impl Env {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(tmp.path()).unwrap();
            std::fs::create_dir(root.join("home")).unwrap();
            Env { tmp, root }
        }

        fn home(&self) -> PathBuf {
            self.tmp.path().join("home")
        }

        fn path(&self, name: &str) -> String {
            self.root.join(name).to_string_lossy().into_owned()
        }

        fn write_legacy(&self, lines: &[String]) {
            std::fs::write(self.home().join(LEGACY_FILE), lines.join("\n")).unwrap();
        }

        fn line(&self, name: &str, seen: &str, ids: [&str; 3]) -> String {
            let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
            serde_json::json!({
                "path": self.path(name), "slug": "s", "last_seen": seen,
                "local_id": some(ids[0]), "doc_id": some(ids[1]), "remote_url": some(ids[2]),
            })
            .to_string()
        }

        /// Each document's name (with `/` on Windows too), `local_id`, `doc_id`, `remote_url` and
        /// `last_seen`.
        fn rows(&self) -> Vec<[String; 5]> {
            let conn = open(&self.home()).unwrap();
            let sql = "SELECT path, local_id, COALESCE(doc_id, ''), COALESCE(remote_url, ''),
                last_seen FROM documents ORDER BY path";
            let mut query = conn.prepare(sql).unwrap();
            let rows = query.query_map([], |r| {
                let path: String = r.get(0)?;
                let name = Path::new(&path).strip_prefix(&self.root).unwrap();
                let name = name
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/");
                Ok([name, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?])
            });
            rows.unwrap().map(Result::unwrap).collect()
        }
    }

    fn setting<T: rusqlite::types::FromSql>(conn: &Connection, name: &str) -> T {
        conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn test_a_new_database_is_set_up() {
        let env = Env::new();
        let conn = open(&env.home()).unwrap();
        assert_eq!(setting::<String>(&conn, "journal_mode"), "wal");
        assert_eq!(setting::<i64>(&conn, "synchronous"), 1, "NORMAL");
        assert_eq!(setting::<i64>(&conn, "busy_timeout"), 5000);
        assert_eq!(setting::<i64>(&conn, "foreign_keys"), 1);
        assert_eq!(
            setting::<i64>(&conn, "user_version"),
            MIGRATIONS.len() as i64
        );
        #[cfg(unix)]
        for name in [DB_FILE, WAL_FILE] {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(env.home().join(name)).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600, "{name}");
        }
    }

    /// The remotes with whether each was set up here and may be uploaded to.
    fn remotes(conn: &Connection) -> Vec<(String, String, bool, Option<bool>)> {
        let sql = "SELECT url, doc_id, is_set_up, may_upload FROM remotes ORDER BY doc_id";
        let mut query = conn.prepare(sql).unwrap();
        let row = |r: &rusqlite::Row| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?));
        let rows = query.query_map([], row).unwrap();
        rows.map(Result::unwrap).collect()
    }

    #[test]
    fn test_remotes_in_use_are_known_but_wait_for_the_user() {
        let known = |url: &str, id: &str| (url.to_string(), id.to_string(), true, None);
        // From the first version of the schema.
        let env = Env::new();
        create_file(&env.home()).unwrap();
        let conn = connect(&env.home()).unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.execute_batch(
            "INSERT INTO documents (local_id, path, slug, doc_id, remote_url, last_seen) VALUES
                 ('a', 'a.md', 'a', 'd1', 'https://one/', '1'),
                 ('b', 'b.md', 'b', 'd1', 'https://one', '1'),
                 ('c', 'c.md', 'c', NULL, 'https://one', '1');
             PRAGMA user_version = 1;",
        )
        .unwrap();
        drop(conn);
        let conn = open(&env.home()).unwrap();
        assert_eq!(remotes(&conn), [known("https://one", "d1")]);

        // From the index before that.
        let env = Env::new();
        env.write_legacy(&[env.line("a.md", "1", ["AAAAAAAAAAAA", "d2", "https://two"])]);
        let conn = open(&env.home()).unwrap();
        assert_eq!(remotes(&conn), [known("https://two", "d2")]);
    }

    #[test]
    fn test_import_keeps_ids_and_merges_lines() {
        let env = Env::new();
        std::fs::create_dir(env.root.join("sub")).unwrap();
        std::fs::write(env.root.join("a.md"), "").unwrap();
        env.write_legacy(&[
            env.line("a.md", "1", ["AAAAAAAAAAAA", "d1", "https://one"]),
            // Another spelling of it, by a CLI that knew nothing of the rest.
            env.line("sub/../a.md", "2", ["", "", ""]),
            "not json".to_string(),
            String::new(),
            r#"{"path": "/no/slug.md"}"#.to_string(),
            // Two files that are gone.
            env.line("gone/b.md", "3", ["BBBBBBBBBBBB", "", ""]),
            env.line("gone/b.md", "4", ["", "d2", ""]),
            env.line("gone/c.md", "5", ["", "", ""]),
            // Cut short by a crash.
            env.line("a.md", "9", ["XXXXXXXXXXXX", "", ""])[..40].to_string(),
        ]);
        std::fs::write(env.home().join("index.lock"), "").unwrap();

        let rows = env.rows();
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(rows[0], ["a.md", "AAAAAAAAAAAA", "d1", "https://one", "2"]);
        assert_eq!(rows[1], ["gone/b.md", "BBBBBBBBBBBB", "d2", "", "4"]);
        assert_eq!(rows[2][1].len(), 12, "a missing ID is generated");
        assert_eq!(rows[2][4], "5");

        let names = || {
            let mut names: Vec<_> = std::fs::read_dir(env.home())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names(), ["index.jsonl.migrated", DB_FILE]);

        // An older verso may write a new one. It stays, unread.
        env.write_legacy(&[env.line("new.md", "6", ["NNNNNNNNNNNN", "", ""])]);
        assert_eq!(env.rows(), rows);
        assert_eq!(names(), ["index.jsonl", "index.jsonl.migrated", DB_FILE]);
    }

    #[cfg(unix)]
    #[test]
    fn test_import_keeps_a_symlinked_document_apart_from_its_target() {
        let env = Env::new();
        std::fs::create_dir(env.root.join("docs")).unwrap();
        std::fs::write(env.root.join("docs/source.md"), "").unwrap();
        std::os::unix::fs::symlink("source.md", env.root.join("docs/demo.md")).unwrap();
        std::os::unix::fs::symlink("docs", env.root.join("link")).unwrap();
        env.write_legacy(&[
            env.line("docs/source.md", "1", ["SSSSSSSSSSSS", "", ""]),
            env.line("docs/demo.md", "2", ["DDDDDDDDDDDD", "", ""]),
            // A directory's link is followed.
            env.line("link/demo.md", "3", ["", "d", ""]),
        ]);
        let rows = env.rows();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0], ["docs/demo.md", "DDDDDDDDDDDD", "d", "", "3"]);
        assert_eq!(rows[1], ["docs/source.md", "SSSSSSSSSSSS", "", "", "1"]);
    }

    #[test]
    fn test_import_gives_two_documents_with_one_id_different_ones() {
        let env = Env::new();
        std::fs::write(env.root.join("here.md"), "").unwrap();
        env.write_legacy(&[
            env.line("gone.md", "2", ["AAAAAAAAAAAA", "", ""]),
            env.line("here.md", "1", ["AAAAAAAAAAAA", "", ""]),
        ]);
        let rows = env.rows();
        assert_eq!(rows[1][1], "AAAAAAAAAAAA", "the one on disk keeps it");
        assert_ne!(rows[0][1], "AAAAAAAAAAAA");
    }

    #[test]
    fn test_a_failed_import_is_tried_again() {
        let env = Env::new();
        // Can't be read as a file.
        std::fs::create_dir(env.home().join(LEGACY_FILE)).unwrap();
        assert!(open(&env.home()).is_err());
        std::fs::remove_dir(env.home().join(LEGACY_FILE)).unwrap();
        env.write_legacy(&[env.line("a.md", "1", ["AAAAAAAAAAAA", "", ""])]);
        assert_eq!(env.rows()[0][1], "AAAAAAAAAAAA");
    }

    #[test]
    fn test_a_newer_database_is_refused_and_left_alone() {
        let env = Env::new();
        let conn = connect_new(&env.home());
        conn.execute_batch("CREATE TABLE later (x); PRAGMA user_version = 7;")
            .unwrap();
        drop(conn);
        env.write_legacy(&[env.line("a.md", "1", ["AAAAAAAAAAAA", "", ""])]);
        let read = || std::fs::read(env.home().join(DB_FILE)).unwrap();
        let before = read();

        let error = format!("{:#}", open(&env.home()).unwrap_err());
        assert!(error.contains("newer version of verso"), "{error}");
        assert!(Monitor::default().check(&env.home()).is_err());
        assert_eq!(read(), before);
        assert!(env.home().join(LEGACY_FILE).exists());
    }

    #[test]
    fn test_the_monitor_notices_a_migration_by_a_newer_verso() {
        let env = Env::new();
        let mut monitor = Monitor::default();
        monitor.check(&env.home()).unwrap();
        let conn = open(&env.home()).unwrap();
        conn.pragma_update(None, "user_version", 7).unwrap();
        let error = monitor.check(&env.home()).unwrap_err().to_string();
        assert!(error.contains("newer version of verso"), "{error}");
        assert!(monitor.current.is_some(), "stays open");
    }

    fn connect_new(home_dir: &Path) -> Connection {
        create_file(home_dir).unwrap();
        connect(home_dir).unwrap()
    }

    /// SQLite doesn't follow a symlink to its shared memory file.
    #[cfg(unix)]
    fn break_shared_memory(env: &Env) {
        std::os::unix::fs::symlink("nowhere", env.home().join("state.db-shm")).unwrap();
    }

    /// A file system without shared memory: some fail when it is used...
    #[cfg(unix)]
    #[test]
    fn test_without_shared_memory_a_rollback_journal_is_used() {
        let env = Env::new();
        break_shared_memory(&env);
        env.write_legacy(&[env.line("a.md", "1", ["AAAAAAAAAAAA", "", ""])]);
        let conn = open(&env.home()).unwrap();
        assert_eq!(setting::<String>(&conn, "journal_mode"), "delete");
        // Others can use it at the same time.
        assert_eq!(env.rows()[0][1], "AAAAAAAAAAAA");
        let sql = "UPDATE documents SET last_seen = '2'";
        assert_eq!(conn.execute(sql, []).unwrap(), 1);
        assert_eq!(env.rows()[0][4], "2");
    }

    /// ...and a database can be moved to one.
    #[cfg(unix)]
    #[test]
    fn test_a_wal_database_is_converted_where_wal_does_not_work() {
        let env = Env::new();
        env.write_legacy(&[env.line("a.md", "1", ["AAAAAAAAAAAA", "", ""])]);
        env.rows();
        break_shared_memory(&env);
        assert_eq!(env.rows()[0][1], "AAAAAAAAAAAA");
        let conn = open(&env.home()).unwrap();
        assert_eq!(setting::<String>(&conn, "journal_mode"), "delete");
    }

    /// ...while SQLite knows of others that they have none.
    #[cfg(unix)]
    #[test]
    fn test_a_vfs_without_wal_gets_a_rollback_journal() {
        let env = Env::new();
        create_file(&env.home()).unwrap();
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE;
        let path = env.home().join(DB_FILE);
        let conn = Connection::open_with_flags_and_vfs(path, flags, "unix-dotfile").unwrap();
        let mut conn = Some(conn);
        let mut warnings = Vec::new();
        prepare(&mut conn, &env.home(), &mut warnings).unwrap();
        assert_eq!(warnings, [rollback_journal_warning("not supported")]);
        let conn = conn.unwrap();
        assert_eq!(setting::<String>(&conn, "journal_mode"), "delete");
        assert_eq!(
            setting::<i64>(&conn, "user_version"),
            MIGRATIONS.len() as i64
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_the_monitor_recovers_when_no_journal_mode_works() {
        let env = Env::new();
        create_file(&env.home()).unwrap();
        break_shared_memory(&env);
        env.write_legacy(&[env.line("a.md", "1", ["AAAAAAAAAAAA", "", ""])]);
        // Another connection keeps the mode from being changed back.
        let other = connect(&env.home()).unwrap();
        other
            .query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .unwrap();
        assert!(user_version(&other).is_err());

        let mut monitor = Monitor::default();
        for _ in 0..3 {
            assert!(monitor.check(&env.home()).is_err());
            assert!(env.home().join(LEGACY_FILE).exists(), "not imported");
        }
        assert_eq!(monitor.count, 1, "doesn't connect again at once");

        drop(other);
        monitor.failed = None;
        let (_, conn) = monitor.check(&env.home()).unwrap();
        let count = conn.query_row("SELECT count(*) FROM documents", [], |r| r.get(0));
        assert_eq!(count, Ok(1i64));
        assert_eq!(env.rows()[0][1], "AAAAAAAAAAAA");
    }

    #[cfg(unix)]
    #[test]
    fn test_a_read_only_directory_can_be_read() {
        use std::os::unix::fs::PermissionsExt;
        let env = Env::new();
        let set_mode = |mode| {
            std::fs::set_permissions(env.home(), PermissionsExt::from_mode(mode)).unwrap();
        };
        let read = || -> Result<Vec<String>> {
            let conn = open_to_read(&env.home())?;
            let mut query = conn.prepare("SELECT local_id FROM documents")?;
            let ids = query.query_map([], |r| r.get(0))?;
            Ok(ids.collect::<rusqlite::Result<_>>()?)
        };
        env.write_legacy(&[env.line("a.md", "1", ["AAAAAAAAAAAA", "", ""])]);
        set_mode(0o500);
        if std::fs::write(env.home().join("probe"), "").is_ok() {
            return; // Root can write anywhere.
        }
        let imported = read();
        set_mode(0o700);
        assert_eq!(imported.unwrap(), ["AAAAAAAAAAAA"], "from index.jsonl");
        env.rows();
        set_mode(0o500);
        let ids = read();
        set_mode(0o700);
        assert_eq!(ids.unwrap(), ["AAAAAAAAAAAA"], "from state.db");
    }

    #[test]
    fn test_a_later_import_keeps_the_earlier_backup() {
        let env = Env::new();
        for name in ["a", "b", "c"] {
            env.write_legacy(&[env.line(name, "1", ["", "", ""])]);
            assert_eq!(env.rows()[0][0], name);
            std::fs::remove_file(env.home().join(DB_FILE)).unwrap();
        }
        for (file, name) in [("", "a"), (".1", "b"), (".2", "c")] {
            let file = env.home().join(format!("index.jsonl.migrated{file}"));
            let backup = std::fs::read_to_string(file).unwrap();
            assert_eq!(backup, env.line(name, "1", ["", "", ""]));
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_an_interrupted_write_is_not_read_from_a_read_only_directory() {
        use std::os::unix::fs::PermissionsExt;
        let env = Env::new();
        env.write_legacy(&[env.line("a.md", "1", ["AAAAAAAAAAAA", "", ""])]);
        let conn = open(&env.home()).unwrap();
        assert_eq!(set_journal_mode(&conn, "DELETE").unwrap(), "delete");
        // Copied halfway through a transaction too large for the cache, the
        // files are as a killed process leaves them.
        conn.pragma_update(None, "cache_size", 5).unwrap();
        conn.execute_batch(
            "BEGIN;
             UPDATE documents SET local_id = 'uncommitted';
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5000)
             INSERT INTO documents (local_id, path, slug, last_seen) SELECT i, i, i, i FROM n;",
        )
        .unwrap();
        let copy = |name: &str| {
            let dir = env.root.join(name);
            std::fs::create_dir(&dir).unwrap();
            for file in [DB_FILE, JOURNAL_FILE] {
                std::fs::copy(env.home().join(file), dir.join(file)).unwrap();
            }
            dir
        };
        let (writable, read_only) = (copy("writable"), copy("read-only"));
        let set_modes = |file, dir| {
            for name in [DB_FILE, JOURNAL_FILE] {
                let mode = PermissionsExt::from_mode(file);
                std::fs::set_permissions(read_only.join(name), mode).unwrap();
            }
            std::fs::set_permissions(&read_only, PermissionsExt::from_mode(dir)).unwrap();
        };
        set_modes(0o400, 0o500);
        if std::fs::write(read_only.join("probe"), "").is_ok() {
            return; // Root can write anywhere.
        }
        let result = open_to_read(&read_only).map(|_| ());
        std::fs::set_permissions(&read_only, PermissionsExt::from_mode(0o700)).unwrap();
        assert!(result.is_err());

        // Where it can be rolled back, it is.
        let conn = open_to_read(&writable).unwrap();
        let sql = "SELECT group_concat(local_id) FROM documents";
        let ids: String = conn.query_row(sql, [], |r| r.get(0)).unwrap();
        assert_eq!(ids, "AAAAAAAAAAAA");
    }

    #[cfg(unix)]
    #[test]
    fn test_a_newer_database_is_not_converted_where_wal_does_not_work() {
        let env = Env::new();
        let conn = open(&env.home()).unwrap();
        conn.pragma_update(None, "user_version", 7).unwrap();
        drop(conn);
        break_shared_memory(&env);
        let read = || std::fs::read(env.home().join(DB_FILE)).unwrap();
        let before = read();
        let error = format!("{:#}", open(&env.home()).unwrap_err());
        assert!(error.contains("newer version of verso"), "{error}");
        assert_eq!(read(), before);
    }

    #[test]
    fn test_the_import_waits_for_an_older_verso_that_is_writing() {
        let env = Env::new();
        let line = |name, id| env.line(name, "1", [id, "", ""]);
        env.write_legacy(&[line("a.md", "AAAAAAAAAAAA")]);
        let lock = verso_core::store::lock_file(&env.home().join("index.lock")).unwrap();
        std::thread::scope(|scope| {
            let import = scope.spawn(|| env.rows());
            std::thread::sleep(Duration::from_millis(300));
            assert!(!import.is_finished());
            env.write_legacy(&[line("a.md", "AAAAAAAAAAAA"), line("b.md", "BBBBBBBBBBBB")]);
            drop(lock);
            let rows = import.join().unwrap();
            assert_eq!(rows.len(), 2, "{rows:?}");
            assert_eq!(rows[1][1], "BBBBBBBBBBBB");
        });
        assert!(!env.home().join("index.lock").exists());
    }

    #[test]
    fn test_nothing_is_imported_without_the_lock() {
        let env = Env::new();
        env.write_legacy(&[env.line("a.md", "1", ["AAAAAAAAAAAA", "", ""])]);
        // Can't be opened as a lock file.
        let lock = env.home().join("index.lock");
        std::fs::create_dir(&lock).unwrap();
        let error = format!("{:#}", open(&env.home()).unwrap_err());
        assert!(error.contains("failed to lock"), "{error}");
        assert!(env.home().join(LEGACY_FILE).exists());
        std::fs::remove_dir(&lock).unwrap();
        assert_eq!(env.rows()[0][1], "AAAAAAAAAAAA");
    }
}
