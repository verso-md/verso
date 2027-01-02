use std::collections::{HashMap, HashSet};
use std::fs;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::config_edit::ConfigEdit;
use crate::identity::contributor_for;
use crate::objects::{Contributor, Revision};

// ---------------------------------------------------------------------------
// Advisory file locking
// ---------------------------------------------------------------------------

/// Default lock wait timeout in seconds. verso-cli's tests have a copy, which
/// must not be longer: `FULL_LOCK_WAIT`.
#[cfg(not(target_arch = "wasm32"))]
const DEFAULT_LOCK_TIMEOUT_SECS: u64 = 30;
/// Maximum lock wait timeout in seconds (bounds `VERSO_LOCK_TIMEOUT`).
#[cfg(not(target_arch = "wasm32"))]
const MAX_LOCK_TIMEOUT_SECS: u64 = 3600;

/// Resolve the configured lock timeout (`VERSO_LOCK_TIMEOUT` in seconds,
/// clamped to `1..=3600`, defaulting to 30s).
#[cfg(not(target_arch = "wasm32"))]
fn configured_lock_timeout() -> Duration {
    let secs = std::env::var("VERSO_LOCK_TIMEOUT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|s| s.clamp(1, MAX_LOCK_TIMEOUT_SECS))
        .unwrap_or(DEFAULT_LOCK_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

/// Canonicalize a lock path for thread-local re-entrancy tracking.
/// Canonicalizes the parent directory (which exists) and appends the file name
/// so symlinks or `..` segments map to the same key.
#[cfg(not(target_arch = "wasm32"))]
fn canonical_lock_key(path: &Path) -> PathBuf {
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(canon_parent) = fs::canonicalize(dir) {
            return canon_parent.join(name);
        }
    }
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(not(target_arch = "wasm32"))]
std::thread_local! {
    /// Active advisory locks on the current thread: canonical path -> (depth, held File).
    /// Keeping the `File` here ensures out-of-order drops of re-entrant guards
    /// never release the OS lock before the final guard drops.
    static LOCK_DEPTH: std::cell::RefCell<HashMap<PathBuf, (usize, fs::File)>> =
        std::cell::RefCell::new(HashMap::new());
}

/// RAII guard for a cross-platform advisory file lock.
///
/// Re-entrant on the same thread (nested acquisitions increment a thread-local
/// depth counter) and `!Send` so it cannot be held across `.await` points.
/// Dropping the last guard for a path on the current thread releases the OS lock.
#[derive(Debug)]
pub struct FileLockGuard {
    #[cfg(not(target_arch = "wasm32"))]
    key: PathBuf,
    _not_send: PhantomData<*const ()>,
}

// Only where `is_file_at` can tell which file is at a path.
#[cfg(all(unix, not(target_arch = "wasm32")))]
impl FileLockGuard {
    /// Keep the lock after its file was moved to `path`, for example with its
    /// directory: this thread then holds the lock of `path`, and no longer that
    /// of the path it was acquired at.
    ///
    /// Fails, and drops this guard, if the locked file isn't the one at `path`,
    /// or if this thread has another guard for the old path or holds the lock of
    /// `path` already.
    pub fn moved_to(mut self, path: &Path) -> Result<Self> {
        let key = canonical_lock_key(path);
        LOCK_DEPTH.with(|depths| {
            let mut map = depths.borrow_mut();
            let Some((1, file)) = map.get(&self.key) else {
                bail!("lock {} is in use more than once", self.key.display());
            };
            let is_there = is_file_at(file, path)
                .with_context(|| format!("failed to check lock file {}", path.display()))?;
            if !is_there {
                bail!("the locked file is not at {}", path.display());
            }
            if map.contains_key(&key) {
                bail!("lock {} is already held", path.display());
            }
            if let Some(held) = map.remove(&self.key) {
                map.insert(key.clone(), held);
            }
            Ok(())
        })?;
        self.key = key;
        Ok(self)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let removed_file = LOCK_DEPTH.with(|depths| {
            let mut map = depths.borrow_mut();
            if let Some((depth, _)) = map.get_mut(&self.key) {
                if *depth > 1 {
                    *depth -= 1;
                    return None;
                }
            }
            map.remove(&self.key).map(|(_, file)| file)
        });
        drop(removed_file);
    }
}

/// Count one more use of a lock this thread holds. Returns whether it does.
#[cfg(not(target_arch = "wasm32"))]
fn reenter(key: &Path) -> bool {
    LOCK_DEPTH.with(|depths| {
        let mut map = depths.borrow_mut();
        let held = map.get_mut(key);
        held.map(|(depth, _)| *depth += 1).is_some()
    })
}

/// Acquire an exclusive advisory lock on `path` using the default timeout
/// (30s, or `VERSO_LOCK_TIMEOUT` seconds).
pub fn lock_file(path: &Path) -> Result<FileLockGuard> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = path;
        Ok(FileLockGuard {
            _not_send: PhantomData,
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        lock_file_with_timeout(path, configured_lock_timeout())
    }
}

/// Acquire an exclusive advisory lock on `path`, waiting up to `timeout`.
///
/// On Unix, the file locked is the one at `path` once this returns, also if its
/// directory was replaced during the wait.
pub fn lock_file_with_timeout(path: &Path, timeout: Duration) -> Result<FileLockGuard> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (path, timeout);
        Ok(FileLockGuard {
            _not_send: PhantomData,
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let key = canonical_lock_key(path);

        // Same-thread re-entrancy: bump depth without re-opening or blocking.
        if reenter(&key) {
            return Ok(FileLockGuard {
                key,
                _not_send: PhantomData,
            });
        }

        let mut waiting = LockWait::new(path, timeout);
        loop {
            let file = open_lock_file(path)
                .with_context(|| format!("failed to open lock file {}", path.display()))?;
            if let Some(guard) = acquire_lock_on_open_file(file, path, &mut waiting)? {
                return Ok(guard);
            }
        }
    }
}

/// Acquire an advisory lock for a read path. Creates the lock file when the
/// directory is writable; on a read-only filesystem or permission-denied
/// directory, falls back to locking an existing file read-only or proceeding
/// unlocked if none exists. Timeouts and other I/O errors are propagated.
pub fn lock_file_for_read(path: &Path) -> Result<Option<FileLockGuard>> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = path;
        Ok(Some(FileLockGuard {
            _not_send: PhantomData,
        }))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let key = canonical_lock_key(path);
        if reenter(&key) {
            return Ok(Some(FileLockGuard {
                key,
                _not_send: PhantomData,
            }));
        }

        let mut waiting = LockWait::new(path, configured_lock_timeout());
        loop {
            let opened = match open_lock_file(path) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::PermissionDenied
                            | std::io::ErrorKind::ReadOnlyFilesystem
                    ) =>
                {
                    match fs::File::open(path) {
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                        opened => opened,
                    }
                }
                opened => opened,
            };
            let file =
                opened.with_context(|| format!("failed to open lock file {}", path.display()))?;
            if let Some(guard) = acquire_lock_on_open_file(file, path, &mut waiting)? {
                return Ok(Some(guard));
            }
        }
    }
}

/// Open the lock file at `path` for writing, creating it if there is none.
#[cfg(not(target_arch = "wasm32"))]
fn open_lock_file(path: &Path) -> std::io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

/// The wait for one lock, over all the files opened for it.
#[cfg(not(target_arch = "wasm32"))]
struct LockWait<'a> {
    path: &'a Path,
    timeout: Duration,
    /// `None` for a timeout too long to represent.
    deadline: Option<std::time::Instant>,
    backoff: Duration,
}

#[cfg(not(target_arch = "wasm32"))]
impl<'a> LockWait<'a> {
    fn new(path: &'a Path, timeout: Duration) -> Self {
        LockWait {
            path,
            timeout,
            deadline: std::time::Instant::now().checked_add(timeout),
            backoff: Duration::from_millis(5),
        }
    }

    /// Sleep until the next try. Fails once the time is up.
    fn sleep(&mut self) -> Result<()> {
        #[cfg(test)]
        tests::report_lock_wait();
        let mut pause = self.backoff;
        if let Some(deadline) = self.deadline {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                let io_err = std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "timed out waiting for lock {} after {}s",
                        self.path.display(),
                        self.timeout.as_secs()
                    ),
                );
                return Err(anyhow::Error::new(io_err));
            }
            pause = pause.min(remaining);
        }
        std::thread::sleep(pause);
        self.backoff = (self.backoff * 2).min(Duration::from_millis(50));
        Ok(())
    }
}

/// Whether `file` is still the one at `path`. A store can be moved away, and
/// another put in its place, while a process waits for its lock.
#[cfg(unix)]
fn is_file_at(file: &fs::File, path: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let ours = file.metadata()?;
    match fs::metadata(path) {
        Ok(now) => Ok((now.dev(), now.ino()) == (ours.dev(), ours.ino())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Windows doesn't move a directory with an open file in it.
#[cfg(not(any(unix, target_arch = "wasm32")))]
fn is_file_at(_file: &fs::File, _path: &Path) -> std::io::Result<bool> {
    Ok(true)
}

/// Lock `file`, just opened at `path`. `None` if it is no longer the file at
/// `path`, which then has to be opened again.
#[cfg(not(target_arch = "wasm32"))]
fn acquire_lock_on_open_file(
    file: fs::File,
    path: &Path,
    waiting: &mut LockWait,
) -> Result<Option<FileLockGuard>> {
    use std::fs::TryLockError;

    // Resolved only now that the file is open, so its directory exists. The
    // callers' own key may not be, if another process was just replacing the
    // directory. A nested acquisition wouldn't find that one, and would wait
    // for this thread's own lock.
    let key = canonical_lock_key(path);
    if reenter(&key) {
        return Ok(Some(FileLockGuard {
            key,
            _not_send: PhantomData,
        }));
    }

    loop {
        match file.try_lock() {
            Ok(()) => {
                let is_current = is_file_at(&file, path)
                    .with_context(|| format!("failed to check lock file {}", path.display()))?;
                if !is_current {
                    // Not at once: whoever replaced it may be about to lock
                    // the new one.
                    drop(file);
                    waiting.sleep()?;
                    return Ok(None);
                }
                LOCK_DEPTH.with(|depths| {
                    depths.borrow_mut().insert(key.clone(), (1, file));
                });
                return Ok(Some(FileLockGuard {
                    key,
                    _not_send: PhantomData,
                }));
            }
            Err(TryLockError::WouldBlock) => waiting.sleep()?,
            Err(TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("failed to lock {}", path.display()));
            }
        }
    }
}

/// Acquire locks for two stores in canonical path order to prevent AB-BA
/// deadlocks when an operation (such as `verso merge`) touches two stores.
pub fn lock_stores(a: &Store, b: &Store) -> Result<(FileLockGuard, Option<FileLockGuard>)> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (a, b);
        Ok((
            FileLockGuard {
                _not_send: PhantomData,
            },
            None,
        ))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        refuse_store_links(&a.verso_dir())?;
        refuse_store_links(&b.verso_dir())?;
        let pa = a.lock_path();
        let pb = b.lock_path();
        let ka = canonical_lock_key(&pa);
        let kb = canonical_lock_key(&pb);
        if ka == kb {
            Ok((lock_file(&pa)?, None))
        } else if ka < kb {
            let g1 = lock_file(&pa)?;
            let g2 = lock_file(&pb)?;
            Ok((g1, Some(g2)))
        } else {
            let g1 = lock_file(&pb)?;
            let g2 = lock_file(&pa)?;
            Ok((g1, Some(g2)))
        }
    }
}

/// Acquire an exclusive lock for `writer` and a read lock for `reader` in
/// canonical path order to prevent AB-BA deadlocks while still allowing
/// `reader` to reside on a read-only directory or mount.
pub fn lock_write_and_read(
    writer: &Store,
    reader: &Store,
) -> Result<(FileLockGuard, Option<FileLockGuard>)> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (writer, reader);
        Ok((
            FileLockGuard {
                _not_send: PhantomData,
            },
            None,
        ))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        refuse_store_links(&writer.verso_dir())?;
        refuse_store_links(&reader.verso_dir())?;
        let pw = writer.lock_path();
        let pr = reader.lock_path();
        let kw = canonical_lock_key(&pw);
        let kr = canonical_lock_key(&pr);
        if kw == kr {
            Ok((lock_file(&pw)?, None))
        } else if kw < kr {
            let gw = lock_file(&pw)?;
            let gr = lock_file_for_read(&pr)?;
            Ok((gw, gr))
        } else {
            let gr = lock_file_for_read(&pr)?;
            let gw = lock_file(&pw)?;
            Ok((gw, gr))
        }
    }
}

/// Resolve the write destination for `write_atomic`, following symlinks. Fails
/// for a link to a file that doesn't exist.
fn resolve_write_target(dest: &Path) -> Result<PathBuf> {
    match fs::canonicalize(dest) {
        Ok(target) => Ok(target),
        Err(_) if !dest.is_symlink() => Ok(dest.to_path_buf()),
        Err(e) => Err(e).with_context(|| format!("failed to follow the link {}", dest.display())),
    }
}

/// What the name of a Markdown file ends in.
const MARKDOWN_EXTENSIONS: &[&str] = &["md", "markdown", "mdown", "mkd", "mkdn", "mdwn"];

/// The working copy is a symlink that leads to something else than a document.
/// Without the full path or the target, as `verso serve` shows it to its clients.
#[derive(Debug, thiserror::Error)]
#[error(
    "{file:?} is a symbolic link to {target}, so verso doesn't use it\n  \
     hint: delete the link, or let it lead to a file that ends in .md and isn't hidden"
)]
pub struct WorkingCopyLink {
    file: String,
    target: &'static str,
}

/// Fail if the working copy at `path` is a symlink, unless it leads to a Markdown
/// file that isn't hidden. The link can come from someone else, like the document,
/// and lead to `~/.zshenv` or `~/.ssh/config`. That such a file has the document's
/// text proves nothing. The folder it is in may be hidden, as some people keep
/// their notes in one.
pub fn check_working_copy_link(path: &Path) -> Result<()> {
    if !path.is_symlink() {
        return Ok(());
    }
    let name = |path: &Path| {
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    };
    let is_markdown = |target: &Path| {
        let extension = target.extension().unwrap_or_default();
        (MARKDOWN_EXTENSIONS.iter()).any(|known| extension.eq_ignore_ascii_case(known))
    };
    let target = match fs::canonicalize(path) {
        Err(_) => "a file that doesn't exist or can't be reached",
        Ok(target) if name(&target).starts_with('.') => "a hidden file",
        Ok(target) if !is_markdown(&target) => "a file that isn't a Markdown file",
        Ok(_) => return Ok(()),
    };
    let file = name(path);
    Err(WorkingCopyLink { file, target }.into())
}

/// Fail if the store directory `verso_dir`, or anything directly in it, is a
/// symlink. Whoever made the store could have verso write what they choose to any
/// file through one, or read it. The files in `objects/` and `asset-blobs/`, which
/// can be many, are checked when they are read.
///
/// By listing the directory, as a file system can take several names for the same.
pub fn refuse_store_links(verso_dir: &Path) -> Result<()> {
    let refuse = |path: &Path| -> Result<()> {
        let below = verso_dir
            .parent()
            .and_then(|dir| path.strip_prefix(dir).ok());
        bail!(
            "{:?} is a symbolic link, so verso doesn't use this document: the link could lead to \
             any file\n  hint: put the file or directory itself there, or delete the link and \
             get the document again",
            below.unwrap_or(path).display().to_string()
        )
    };
    if verso_dir.is_symlink() {
        return refuse(verso_dir);
    }
    let failed = || format!("failed to read {}", verso_dir.display());
    let entries = match fs::read_dir(verso_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries.with_context(failed)?,
    };
    for entry in entries {
        let entry = entry.with_context(failed)?;
        // It can be gone by now, as a temporary file is.
        if entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
            return refuse(&entry.path());
        }
    }
    Ok(())
}

/// Read a file in `objects/` or `asset-blobs/`, but nothing through a symlink there.
fn read_stored(path: &Path) -> std::io::Result<Vec<u8>> {
    if !fs::symlink_metadata(path)?.is_file() {
        let kind = std::io::ErrorKind::InvalidData;
        return Err(std::io::Error::new(kind, "it is not a regular file"));
    }
    fs::read(path)
}

/// Another program changed the working copy between verso reading it and
/// replacing it, so [`Store::replace_working_copy`] left it alone.
#[derive(Debug, thiserror::Error)]
#[error(
    "{} was changed by another program while verso was updating it; that change was kept and HEAD was not moved, so try again",
    path.display()
)]
pub struct WorkingCopyChanged {
    pub path: PathBuf,
}

/// The file's bytes, or `None` if there is no file.
fn read_if_exists(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => {
            Err(e).with_context(|| format!("failed to read working copy: {}", path.display()))
        }
    }
}

/// Write `bytes` to a sibling temporary file in the same directory and rename
/// it atomically over `dest`. Callers should hold the store lock.
///
/// If `dest` is a symlink (e.g. a symlinked working copy `demo.md -> far.md`),
/// writes atomically beside the resolved target so the symlink is preserved. Fails
/// if the target does not exist.
/// Existing file permissions are applied before writing any bytes.
fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<()> {
    write_atomic_if(dest, bytes, || Ok(()))
}

/// [`write_atomic`], calling `check` once the temporary file is written and
/// synced, immediately before the rename. If it fails, `dest` is left alone
/// and its error is returned as is.
fn write_atomic_if(dest: &Path, bytes: &[u8], check: impl FnOnce() -> Result<()>) -> Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    // Follow symlinks so atomic rename updates the target rather than replacing
    // a symlinked working copy with a regular file.
    let target = resolve_write_target(dest)?;

    let existing_perms = fs::metadata(&target).ok().map(|m| m.permissions());

    let parent = target
        .parent()
        .with_context(|| format!("path has no parent directory: {}", target.display()))?;
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".verso-tmp-{}-{}", std::process::id(), seq));

    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(ref perms) = existing_perms {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        opts.mode(perms.mode());
    }
    // Create the temp file before arming cleanup so an AlreadyExists failure
    // never removes a pre-existing file this call did not create.
    let mut f = opts
        .open(&tmp_path)
        .with_context(|| format!("failed to create temp file for {}", target.display()))?;

    let write_res = (|| -> std::io::Result<()> {
        if let Some(perms) = existing_perms {
            f.set_permissions(perms)?;
        }
        f.write_all(bytes)?;
        f.sync_data()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e)
            .with_context(|| format!("failed to write temp file for {}", target.display()));
    }

    if let Err(e) = check() {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    if let Err(e) = fs::rename(&tmp_path, &target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e).with_context(|| format!("failed to replace {}", target.display()));
    }

    Ok(())
}

/// Change settings in the `config.toml` of the store directory `verso_dir`, under
/// its lock and atomically. Everything that `edit` doesn't change is kept.
/// Returns whether the file changed. Fails without changing it if the result isn't
/// a valid [`Config`]. For a directory that isn't a [`Store`], such as one that is
/// still to be migrated.
pub fn edit_config_in(
    verso_dir: &Path,
    edit: impl FnOnce(&mut ConfigEdit) -> Result<()>,
) -> Result<bool> {
    refuse_store_links(verso_dir)?;
    let _guard = lock_file(&verso_dir.join("lock"))?;
    let path = verso_dir.join("config.toml");
    let content = fs::read_to_string(&path).context("failed to read config.toml")?;
    let mut config = ConfigEdit::parse(&content)?;
    let old = config.to_string();
    edit(&mut config)?;
    let new = config.to_string();
    toml::from_str::<Config>(&new).context("failed to parse config.toml")?;
    if new == old {
        return Ok(false);
    }
    write_atomic(&path, new.as_bytes()).context("failed to write config.toml")?;
    Ok(true)
}

/// Create a directory in `dir` in which to put a new store together.
fn create_staging_dir(dir: &Path) -> Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    loop {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".verso-tmp-init-{}-{n}", std::process::id()));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            // Left behind by an interrupted process that had the same ID.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(e).with_context(|| format!("failed to create {}", path.display()));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Config types
// ---------------------------------------------------------------------------

/// The format version written to `config.toml` as `spec_version` (spec
/// Appendix D.1). Separate from the bundle `format_version` and from the
/// `verso-rev-v1` ID prefix.
pub const SPEC_VERSION: &str = "1.0";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub spec_version: String,
    #[serde(default)]
    pub document: DocumentConfig,
    /// `None` if its email is blank, as that names nobody.
    #[serde(default, deserialize_with = "author_with_email")]
    pub author: Option<AuthorConfig>,
    #[serde(default)]
    pub merge: MergeConfig,
    #[serde(default, skip_serializing_if = "SyncConfig::is_default")]
    pub sync: SyncConfig,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub remotes: HashMap<String, RemoteConfig>,
}

impl Config {
    /// Whether background sync may push to the remote named `remote`: its own
    /// `auto_push`, or without one, the document's in `[sync]`. On by default.
    pub fn auto_push(&self, remote: &str) -> bool {
        let own = self.remotes.get(remote).and_then(|r| r.auto_push);
        own.or(self.sync.auto_push).unwrap_or(true)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncConfig {
    /// `false` keeps background sync from pushing (see [`Config::auto_push`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_push: Option<bool>,
    /// `true` keeps the local daemon from syncing the document at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded: Option<bool>,
}

impl SyncConfig {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeConfig {
    #[serde(default = "default_true")]
    pub auto_resolve: bool,
}

impl Default for MergeConfig {
    fn default() -> Self {
        Self { auto_resolve: true }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DocumentConfig {
    /// Deprecated singular alias for `assets_dirs`; equivalent to a one-element list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets_dirs: Option<Vec<String>>,
}

fn default_assets_dir() -> String {
    "assets".to_string()
}

impl DocumentConfig {
    /// Resolve the configured asset directories (relative paths), honoring the
    /// deprecated singular `assets_dir` alias. Errors if both keys are set,
    /// since which one wins would let two implementations compute different
    /// asset lists — and therefore different revision IDs — from the same config.
    pub fn resolve_assets_dirs(&self) -> Result<Vec<String>> {
        let dirs = match (&self.assets_dir, &self.assets_dirs) {
            (Some(_), Some(_)) => {
                bail!("config has both assets_dir and assets_dirs; remove one and retry")
            }
            (None, Some(dirs)) => dirs.clone(),
            (Some(dir), None) => vec![dir.clone()],
            (None, None) => vec![default_assets_dir()],
        };
        for dir in &dirs {
            validate_assets_dir_entry(dir)?;
        }
        Ok(dirs)
    }
}

/// Reject an `assets_dirs` entry that is lexically absolute or escapes its
/// base via a `..` component. `strip_prefix`-based containment checks
/// downstream of this can't distinguish "coincidentally under the root" from
/// "actually relative and non-traversing" once the path has already been
/// joined, so this must run on the raw config string first.
fn validate_assets_dir_entry(dir: &str) -> Result<()> {
    if dir.is_empty() {
        return Ok(());
    }
    let path = Path::new(dir);
    if path.is_absolute()
        || path.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        bail!(
            "config: assets_dirs entry {:?} must be a relative path with no '..' segments",
            dir
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthorConfig {
    pub name: String,
    pub email: String,
}

impl AuthorConfig {
    /// The contributor that writes are recorded as: this person, or `agent`
    /// acting for them. The ID always comes from the email. Older versions saved
    /// one as `contributor_id`, which is the old email's once the email is edited.
    pub fn contributor(&self, agent: Option<String>) -> Contributor {
        contributor_for(self.name.clone(), self.email.clone(), agent)
    }
}

fn author_with_email<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<AuthorConfig>, D::Error> {
    let author = Option::<AuthorConfig>::deserialize(deserializer)?;
    // Trimmed as in the other sources: a stray space would make another ID.
    let author = author.map(|a| AuthorConfig {
        email: a.email.trim().to_string(),
        ..a
    });
    Ok(author.filter(|a| !a.email.is_empty()))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemoteConfig {
    pub url: String,
    #[serde(default)]
    pub doc_id: String,
    /// Overrides `[sync] auto_push` for this remote (see
    /// [`Config::auto_push`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_push: Option<bool>,
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

/// Check that a filename is a valid content-addressed object name
/// (64-char lowercase hex SHA-256 digest).
pub fn is_valid_object_name(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Derive the store directory name from a stem: `.verso.<stem>/`
fn store_dir_name(stem: &str) -> String {
    format!(".verso.{}", stem)
}

/// Extract stem from a `.md` filename. Returns None if not a `.md` file or if the
/// stem is unsafe (empty, contains path separators, or is `.` / `..`).
pub fn stem_from_md_filename(filename: &str) -> Option<&str> {
    let stem = filename.strip_suffix(".md")?;
    if stem.is_empty() || stem.contains('/') || stem.contains('\\') || stem == "." || stem == ".." {
        return None;
    }
    Some(stem)
}

#[derive(Debug)]
pub struct Store {
    /// Directory containing the working copy and `.verso.<stem>/`.
    pub root: PathBuf,
    /// The stem (filename without `.md`) that identifies this store.
    pub stem: String,
}

impl Store {
    // -- Construction -------------------------------------------------------

    /// Open an existing verso store for a given `.md` file.
    ///
    /// Looks for `.verso.<stem>/` co-located with the file. No walk-up search.
    /// If not found but `.verso/` exists, emits a descriptive error directing
    /// user to `verso migrate`.
    pub fn open_for_file(file_path: &Path) -> Result<Store> {
        let file_path = if file_path.is_absolute() {
            file_path.to_path_buf()
        } else {
            std::env::current_dir()
                .context("failed to get current directory")?
                .join(file_path)
        };

        let dir = file_path
            .parent()
            .with_context(|| format!("file has no parent directory: {}", file_path.display()))?;

        let filename = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .with_context(|| format!("invalid filename: {}", file_path.display()))?;

        let stem = stem_from_md_filename(filename).with_context(|| {
            format!(
                "expected a .md file, got: {} (hint: verso commands require a .md file argument)",
                filename
            )
        })?;

        let store_dir = dir.join(store_dir_name(stem));
        if store_dir.is_dir() {
            refuse_store_links(&store_dir)?;
            return Ok(Store {
                root: dir.to_path_buf(),
                stem: stem.to_string(),
            });
        }

        // Check for legacy `.verso/` to provide a helpful migration error.
        if dir.join(".verso").is_dir() {
            bail!(
                "found legacy .verso/ store but no .verso.{}/ store — run `verso migrate {}.md` to upgrade",
                stem,
                stem
            );
        }

        bail!(
            "no store found for {}: .verso.{}/ does not exist alongside the file",
            file_path.display(),
            stem
        );
    }

    /// Initialize a new verso document store for `<stem>.md` in `dir`.
    ///
    /// Creates `.verso.<stem>/` directory structure, initial `config.toml`,
    /// empty `comments.jsonl`, and a HEAD pointing to `null`.
    /// Creates `<stem>.md` as an empty file if it does not already exist.
    ///
    /// The store appears complete, in one step, and never in place of one that
    /// another process created meanwhile. If this fails, it leaves none behind.
    /// The new store isn't locked: others can use it before this returns.
    pub fn init(dir: &Path, stem: &str) -> Result<Store> {
        Self::init_with(dir, stem, || {})
    }

    /// [`Store::init`], calling `before_move` before the store is moved into place.
    fn init_with(dir: &Path, stem: &str, before_move: impl FnOnce()) -> Result<Store> {
        // Validate stem using the same rules as stem_from_md_filename.
        if stem.is_empty()
            || stem.contains('/')
            || stem.contains('\\')
            || stem == "."
            || stem == ".."
        {
            bail!(
                "invalid stem {:?}: must be non-empty and contain no path separators",
                stem
            );
        }

        let verso_dir = dir.join(store_dir_name(stem));
        if verso_dir.exists() {
            bail!(".verso.{}/ already exists in {}", stem, dir.display());
        }
        refuse_store_links(&verso_dir)?;
        check_working_copy_link(&dir.join(format!("{stem}.md")))?;

        fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
        let staged = create_staging_dir(dir)?;
        let moved = Self::write_new_store(&staged).and_then(|()| {
            before_move();
            // Fails if there is a store by now: it isn't empty.
            fs::rename(&staged, &verso_dir).with_context(|| {
                if verso_dir.exists() {
                    format!(".verso.{}/ already exists in {}", stem, dir.display())
                } else {
                    format!("failed to create {}", verso_dir.display())
                }
            })
        });
        if let Err(e) = moved {
            let _ = fs::remove_dir_all(&staged);
            return Err(e);
        }

        // Create working copy file if it doesn't already exist.
        let working_copy = dir.join(format!("{}.md", stem));
        if !working_copy.exists() {
            if let Err(e) = fs::write(&working_copy, "") {
                let _ = fs::remove_dir_all(&verso_dir);
                return Err(e).context("failed to create working copy file");
            }
        }

        Ok(Store {
            root: dir.to_path_buf(),
            stem: stem.to_string(),
        })
    }

    /// Write the files of a new store into the empty directory `verso_dir`.
    fn write_new_store(verso_dir: &Path) -> Result<()> {
        // Create directory structure.
        fs::create_dir(verso_dir.join("objects")).context("failed to create objects/")?;
        fs::create_dir(verso_dir.join("asset-blobs")).context("failed to create asset-blobs/")?;

        // Write HEAD as "null".
        fs::write(verso_dir.join("HEAD"), "null\n").context("failed to write HEAD")?;

        // Write empty comments.jsonl.
        fs::write(verso_dir.join("comments.jsonl"), "")
            .context("failed to write comments.jsonl")?;

        // Write empty contributors.jsonl.
        fs::write(verso_dir.join("contributors.jsonl"), "")
            .context("failed to write contributors.jsonl")?;

        // Build and write config.toml.
        let config = Config {
            spec_version: SPEC_VERSION.to_string(),
            document: DocumentConfig::default(),
            author: None,
            merge: MergeConfig::default(),
            sync: SyncConfig::default(),
            remotes: HashMap::new(),
        };
        let config_str =
            toml::to_string_pretty(&config).context("failed to serialize config.toml")?;
        fs::write(verso_dir.join("config.toml"), config_str).context("failed to write config.toml")
    }

    // -- Paths --------------------------------------------------------------

    /// Return the `.verso.<stem>/` directory path.
    pub fn verso_dir(&self) -> PathBuf {
        self.root.join(store_dir_name(&self.stem))
    }

    /// Path to the per-store advisory lock file (`.verso.<stem>/lock`).
    pub fn lock_path(&self) -> PathBuf {
        self.verso_dir().join("lock")
    }

    /// Acquire an exclusive advisory lock on this store (`.verso.<stem>/lock`).
    ///
    /// Re-entrant on the same thread; `!Send` so it cannot be held across `.await`.
    pub fn lock(&self) -> Result<FileLockGuard> {
        // Not only when the store is opened, which a daemon may have done long ago.
        refuse_store_links(&self.verso_dir())?;
        lock_file(&self.lock_path())
    }

    /// Acquire an exclusive advisory lock on this store with an explicit timeout.
    pub fn lock_with_timeout(&self, timeout: Duration) -> Result<FileLockGuard> {
        refuse_store_links(&self.verso_dir())?;
        lock_file_with_timeout(&self.lock_path(), timeout)
    }

    /// Acquire the store lock for a read path (falls back to unlocked read only
    /// on read-only filesystems where the lock file does not exist).
    pub fn read_lock(&self) -> Result<Option<FileLockGuard>> {
        refuse_store_links(&self.verso_dir())?;
        lock_file_for_read(&self.lock_path())
    }

    fn head_path(&self) -> PathBuf {
        self.verso_dir().join("HEAD")
    }

    fn objects_dir(&self) -> PathBuf {
        self.verso_dir().join("objects")
    }

    fn object_path(&self, hash: &str) -> PathBuf {
        self.objects_dir().join(hash)
    }

    fn config_path(&self) -> PathBuf {
        self.verso_dir().join("config.toml")
    }

    fn comments_path(&self) -> PathBuf {
        self.verso_dir().join("comments.jsonl")
    }

    fn contributors_path(&self) -> PathBuf {
        self.verso_dir().join("contributors.jsonl")
    }

    /// Return the working copy path: `<root>/<stem>.md`
    pub fn working_copy_path(&self) -> PathBuf {
        self.root.join(format!("{}.md", self.stem))
    }

    /// Return the configured assets directory paths (relative to the working
    /// copy location), resolving the deprecated singular `assets_dir` alias.
    pub fn assets_dirs(&self) -> Result<Vec<PathBuf>> {
        let config = self.read_config()?;
        let dirs = config.document.resolve_assets_dirs()?;
        Ok(dirs.iter().map(|d| self.root.join(d)).collect())
    }

    // -- HEAD ---------------------------------------------------------------

    /// Read the current HEAD revision ID. Returns `None` if HEAD is `"null"`.
    pub fn read_head(&self) -> Result<Option<String>> {
        let _guard = self.read_lock()?;
        let content = fs::read_to_string(self.head_path()).context("failed to read HEAD")?;
        let trimmed = content.trim();
        if trimmed == "null" {
            Ok(None)
        } else {
            Ok(Some(trimmed.to_string()))
        }
    }

    /// Write a revision ID to HEAD.
    pub fn write_head(&self, rev_id: &str) -> Result<()> {
        let _guard = self.lock()?;
        write_atomic(&self.head_path(), format!("{}\n", rev_id).as_bytes())
            .context("failed to write HEAD")
    }

    // -- Objects ------------------------------------------------------------

    /// Store raw bytes as a content-addressed object.
    ///
    /// Validates `hash` is a 64-character lowercase hex string and verifies it
    /// matches the content before writing. Objects that start with the
    /// `verso-rev-v1` header and parse successfully as a `Revision` are
    /// validated via their computed rev_id; all other objects (including content
    /// blobs that coincidentally start with that header but fail to parse as a
    /// revision) are validated by SHA256 of the bytes.
    ///
    /// The write uses `create_new` to avoid TOCTOU races and symlink following.
    pub fn store_object(&self, hash: &str, data: &[u8]) -> Result<()> {
        use sha2::{Digest, Sha256};
        use std::io::Write;

        if !is_valid_object_name(hash) {
            bail!("invalid object hash: {:?}", hash);
        }

        // Fast path: skip validation if object already exists.
        let path = self.object_path(hash);
        if path.exists() {
            return Ok(());
        }

        // Validate hash against content. If the data looks like a revision
        // object and parses successfully, validate via rev_id. Otherwise
        // (including content blobs that happen to start with the revision
        // header but fail to parse), validate via SHA256.
        let mut parse_err: Option<String> = None;
        let validated_as_revision = if data.starts_with(b"verso-rev-v1\n") {
            if let Ok(text) = std::str::from_utf8(data) {
                let parsed = Revision::from_storage_format(text);
                if let Err(e) = &parsed {
                    parse_err = Some(format!("{e:#}"));
                }
                if let Ok(rev) = parsed {
                    // Reject revision-shaped objects that violate the parent
                    // invariants outright rather than classifying them as blobs,
                    // so store and bundle verification agree on what is a revision.
                    rev.validate_parents()
                        .with_context(|| format!("invalid revision object {}", hash))?;
                    if rev.rev_id != hash {
                        bail!(
                            "revision object hash mismatch: expected {}, computed {}",
                            hash,
                            rev.rev_id
                        );
                    }
                    true
                } else {
                    false // parse failed; fall back to SHA256
                }
            } else {
                false // not UTF-8; fall back to SHA256
            }
        } else {
            false
        };

        if !validated_as_revision {
            let actual = hex::encode(Sha256::digest(data));
            if actual != hash {
                if let Some(e) = parse_err {
                    bail!(
                        "object hash mismatch: expected {}, computed {} (as a revision it is also invalid: {})",
                        hash,
                        actual,
                        e
                    );
                }
                bail!(
                    "object hash mismatch: expected {}, computed {}",
                    hash,
                    actual
                );
            }
        }

        // Use create_new to atomically create the file, avoiding TOCTOU races
        // and symlink following. AlreadyExists means a concurrent writer beat
        // us to it — treat that as success.
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                f.write_all(data)
                    .with_context(|| format!("failed to write object {}", hash))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(e).with_context(|| format!("failed to create object {}", hash));
            }
        }
        Ok(())
    }

    /// Directory containing content-addressed asset blobs.
    pub fn asset_blobs_dir(&self) -> PathBuf {
        self.verso_dir().join("asset-blobs")
    }

    /// Path to the asset blob for a given SHA256 hex digest.
    pub fn asset_blob_path(&self, hash: &str) -> PathBuf {
        self.asset_blobs_dir().join(hash)
    }

    /// Store raw bytes as a content-addressed asset blob under
    /// `asset-blobs/<hash>`. Validates `hash` is a 64-character lowercase
    /// hex SHA256 digest matching `data` before writing.
    ///
    /// Mirrors `store_object`'s atomic, symlink-safe write: `create_new`
    /// avoids both TOCTOU races and following an existing path (including a
    /// dangling symlink planted at the target), and an `AlreadyExists` error
    /// is treated as success since blobs are immutable and content-addressed.
    pub fn store_asset_blob(&self, hash: &str, data: &[u8]) -> Result<()> {
        use sha2::{Digest, Sha256};
        use std::io::Write;

        if !is_valid_object_name(hash) {
            bail!("invalid asset blob hash: {:?}", hash);
        }

        let path = self.asset_blob_path(hash);
        if path.exists() {
            return Ok(());
        }

        let actual = hex::encode(Sha256::digest(data));
        if actual != hash {
            bail!(
                "asset blob hash mismatch: expected {}, computed {}",
                hash,
                actual
            );
        }

        // `asset-blobs/` is optional on disk (spec Section 22.2): git does not
        // track empty directories, so a store committed to git and freshly
        // cloned has none until the first asset is stored.
        fs::create_dir_all(self.asset_blobs_dir()).context("failed to create asset-blobs/")?;

        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                f.write_all(data)
                    .with_context(|| format!("failed to write asset blob {}", hash))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(e).with_context(|| format!("failed to create asset blob {}", hash));
            }
        }
        Ok(())
    }

    /// Check whether an asset blob exists in the store.
    ///
    /// Returns `false` (rather than erroring) for a malformed `hash`, since
    /// this validates the same object-name format `store_asset_blob` writes
    /// under — an invalid name can never correspond to a real blob, so this
    /// also closes off any path-traversal probing (e.g. `hash = "../HEAD"`).
    /// Also `false` for anything but a file, such as a directory with a
    /// hash-like name in a corrupted store: it holds no content to read.
    pub fn asset_blob_exists(&self, hash: &str) -> bool {
        is_valid_object_name(hash)
            && fs::symlink_metadata(self.asset_blob_path(hash)).is_ok_and(|meta| meta.is_file())
    }

    /// List the hex hashes of every asset blob currently on disk, sorted.
    ///
    /// Skips any directory entry that isn't a regular file even if its name
    /// looks like a hash (e.g. a stray directory from a corrupted store), so
    /// a later `delete_asset_blob` on the returned names never hits an
    /// "is a directory" error.
    pub fn list_asset_blob_hashes(&self) -> Result<Vec<String>> {
        let dir = self.asset_blobs_dir();
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("failed to read {}", dir.display())),
        };

        let mut hashes = Vec::new();
        for entry in entries {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !is_valid_object_name(&name) {
                continue;
            }
            let is_file = entry
                .file_type()
                .with_context(|| format!("failed to get file type for asset blob {}", name))?
                .is_file();
            if is_file {
                hashes.push(name);
            }
        }
        hashes.sort();
        Ok(hashes)
    }

    /// Size in bytes of an asset blob on disk.
    pub fn asset_blob_size(&self, hash: &str) -> Result<u64> {
        if !is_valid_object_name(hash) {
            bail!("invalid asset blob hash: {:?}", hash);
        }
        let path = self.asset_blob_path(hash);
        Ok(fs::metadata(&path)
            .with_context(|| format!("asset blob not found: {}", hash))?
            .len())
    }

    /// Delete an asset blob from disk, returning the number of bytes freed.
    pub fn delete_asset_blob(&self, hash: &str) -> Result<u64> {
        let _guard = self.lock()?;
        if !is_valid_object_name(hash) {
            bail!("invalid asset blob hash: {:?}", hash);
        }
        let path = self.asset_blob_path(hash);
        let size = fs::metadata(&path)
            .with_context(|| format!("asset blob not found: {}", hash))?
            .len();
        fs::remove_file(&path).with_context(|| format!("failed to delete asset blob {}", hash))?;
        Ok(size)
    }

    /// Delete an asset blob whose size the caller already knows (e.g. from a
    /// prior `asset_blob_size` call), avoiding a redundant `stat` on removal.
    pub fn remove_asset_blob(&self, hash: &str) -> Result<()> {
        let _guard = self.lock()?;
        if !is_valid_object_name(hash) {
            bail!("invalid asset blob hash: {:?}", hash);
        }
        let path = self.asset_blob_path(hash);
        fs::remove_file(&path).with_context(|| format!("failed to delete asset blob {}", hash))
    }

    /// Read raw bytes of a content-addressed object, and check that they are the
    /// ones `hash` stands for. `hash` can come from someone else's revision.
    pub fn read_object(&self, hash: &str) -> Result<Vec<u8>> {
        if !is_valid_object_name(hash) {
            bail!("invalid object hash: {hash:?}");
        }
        let data = read_stored(&self.object_path(hash))
            .with_context(|| format!("object not found: {}", hash))?;
        let is_revision = || {
            let text = std::str::from_utf8(&data).ok();
            text.and_then(|text| Revision::from_storage_format(text).ok())
                .is_some_and(|rev| rev.rev_id == hash)
        };
        if crate::objects::compute_asset_hash(&data).0 != hash && !is_revision() {
            bail!("object {hash} is corrupted: its content does not match its name");
        }
        Ok(data)
    }

    /// Check whether an object exists in the store.
    pub fn object_exists(&self, hash: &str) -> bool {
        is_valid_object_name(hash) && self.object_path(hash).exists()
    }

    /// Read raw bytes of a content-addressed asset blob, and check that they are
    /// the ones `hash` stands for.
    pub fn read_asset_blob(&self, hash: &str) -> Result<Vec<u8>> {
        if !is_valid_object_name(hash) {
            bail!("invalid asset blob hash: {hash:?}");
        }
        let data = read_stored(&self.asset_blob_path(hash))
            .with_context(|| format!("asset blob not found: {}", hash))?;
        if crate::objects::compute_asset_hash(&data).0 != hash {
            bail!("asset blob {hash} is corrupted: its content does not match its recorded hash");
        }
        Ok(data)
    }

    // -- Working copy -------------------------------------------------------

    /// Read the working copy file as a UTF-8 string.
    pub fn read_working_copy(&self) -> Result<String> {
        let _guard = self.read_lock()?;
        self.check_working_copy_link()?;
        let path = self.working_copy_path();
        fs::read_to_string(&path)
            .with_context(|| format!("failed to read working copy: {}", path.display()))
    }

    /// Read the working copy, or `None` if there is no file. The result is
    /// what [`Store::replace_working_copy`] takes as `seen`.
    pub fn read_working_copy_if_exists(&self) -> Result<Option<String>> {
        let _guard = self.read_lock()?;
        self.check_working_copy_link()?;
        let path = self.working_copy_path();
        match read_if_exists(&path)? {
            Some(bytes) => Ok(Some(String::from_utf8(bytes).with_context(|| {
                format!("working copy is not valid UTF-8: {}", path.display())
            })?)),
            None => Ok(None),
        }
    }

    /// [`check_working_copy_link`] for this store. Reading and replacing the
    /// working copy check it too. Commands that store something before that call this
    /// first.
    pub fn check_working_copy_link(&self) -> Result<()> {
        check_working_copy_link(&self.working_copy_path())
    }

    /// Replace the working copy with `content`, but only if it still holds
    /// `seen`, the text the caller read and built `content` from (`None`: no
    /// file). Otherwise fails with [`WorkingCopyChanged`] and leaves the file
    /// alone. A file that already holds `content` is not rewritten.
    ///
    /// The store lock doesn't cover other programs, so the file is compared
    /// again immediately before the rename. An edit landing between those two
    /// system calls can still be lost; the OS offers no way to close that.
    ///
    /// Call this before `write_head`: if HEAD moved first and the file was
    /// then left alone, the next commit would undo the revision.
    pub fn replace_working_copy(&self, seen: Option<&str>, content: &str) -> Result<()> {
        self.replace_working_copy_with(seen, content, || {})
    }

    /// `before_check` runs between writing the temporary file and the final
    /// comparison, for tests to change the file there.
    fn replace_working_copy_with(
        &self,
        seen: Option<&str>,
        content: &str,
        before_check: impl FnOnce(),
    ) -> Result<()> {
        let _guard = self.lock()?;
        let path = self.working_copy_path();
        let check = |now: Option<Vec<u8>>| -> Result<()> {
            if now.as_deref() == seen.map(str::as_bytes) {
                return Ok(());
            }
            Err(WorkingCopyChanged { path: path.clone() }.into())
        };
        self.check_working_copy_link()?;
        let now = read_if_exists(&path)?;
        if now.as_deref() == Some(content.as_bytes()) {
            return Ok(());
        }
        check(now)?;
        write_atomic_if(&path, content.as_bytes(), || {
            before_check();
            check(read_if_exists(&path)?)
        })
    }

    /// Write content to the working copy file atomically via temp file + rename,
    /// whatever the file holds: an edit another program just made is lost. For
    /// setting up a file (tests do); anything replacing a document's text must
    /// use [`Store::replace_working_copy`].
    pub fn overwrite_working_copy(&self, content: &str) -> Result<()> {
        let _guard = self.lock()?;
        self.check_working_copy_link()?;
        let path = self.working_copy_path();
        write_atomic(&path, content.as_bytes())
            .with_context(|| format!("failed to write working copy: {}", path.display()))
    }

    // -- Config -------------------------------------------------------------

    /// Parse `.verso.<stem>/config.toml`.
    pub fn read_config(&self) -> Result<Config> {
        let _guard = self.read_lock()?;
        let content =
            fs::read_to_string(self.config_path()).context("failed to read config.toml")?;
        toml::from_str(&content).context("failed to parse config.toml")
    }

    /// Replace `.verso.<stem>/config.toml` with `config`. This loses comments and
    /// settings that [`Config`] doesn't have, so it is only for tests. To change a
    /// setting, use the methods below.
    #[doc(hidden)]
    pub fn write_config(&self, config: &Config) -> Result<()> {
        let _guard = self.lock()?;
        let content = toml::to_string_pretty(config).context("failed to serialize config.toml")?;
        write_atomic(&self.config_path(), content.as_bytes()).context("failed to write config.toml")
    }

    /// [`edit_config_in`] for this store.
    fn edit_config(&self, edit: impl FnOnce(&mut ConfigEdit) -> Result<()>) -> Result<()> {
        edit_config_in(&self.verso_dir(), edit).map(|_| ())
    }

    /// Set the name and email in `[author]`, and remove a `contributor_id` that
    /// an older version saved.
    pub fn set_author(&self, author: &AuthorConfig) -> Result<()> {
        self.edit_config(|config| config.set_author(author))
    }

    /// Add the remote `name`, or change its URL and document ID. An `auto_push`
    /// it already has is kept unless `remote` has its own.
    pub fn set_remote(&self, name: &str, remote: &RemoteConfig) -> Result<()> {
        self.edit_config(|config| config.set_remote(name, remote))
    }

    /// Remove the remote `name`, if there is one.
    pub fn remove_remote(&self, name: &str) -> Result<()> {
        self.edit_config(|config| config.remove_remote(name))
    }

    /// Set `[sync] excluded`.
    pub fn set_excluded(&self, excluded: bool) -> Result<()> {
        self.edit_config(|config| config.set_excluded(Some(excluded)))
    }

    // -- Revisions ----------------------------------------------------------

    /// Read and parse a revision object from the object store.
    pub fn read_revision(&self, rev_id: &str) -> Result<Revision> {
        // It can come from someone else, as `HEAD` or a parent, and be a path.
        if !is_valid_object_name(rev_id) {
            bail!("invalid revision ID: {rev_id:?}");
        }
        let path = self.object_path(rev_id);
        let data = match read_stored(&path) {
            Ok(data) => data,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(err).context(format!(
                    "revision object not found: {} ({})",
                    rev_id,
                    path.display()
                ));
            }
            Err(err) => {
                return Err(err).context(format!(
                    "failed to read revision object: {} ({})",
                    rev_id,
                    path.display()
                ));
            }
        };
        if data.is_empty() {
            bail!(
                "revision {} is truncated: object file is empty ({})",
                rev_id,
                path.display()
            );
        }
        let text = String::from_utf8(data).with_context(|| {
            format!(
                "revision {} contains invalid UTF-8 — the object may be corrupted ({})",
                rev_id,
                path.display()
            )
        })?;
        let rev = Revision::from_storage_format(&text)
            .with_context(|| format!("failed to parse revision {} ({})", rev_id, path.display()))?;
        if rev.rev_id != rev_id {
            bail!(
                "revision {} is corrupted: stored content does not match its filename\n  \
                 computed ID: {}\n  \
                 file: {}",
                rev_id,
                rev.rev_id,
                path.display()
            );
        }
        Ok(rev)
    }

    /// Serialize a revision and store both the revision object and the content
    /// blob (if not already present).
    pub fn store_revision(&self, rev: &Revision) -> Result<()> {
        rev.validate_parents()?;
        let storage = rev.to_storage_format();
        self.store_object(&rev.rev_id, storage.as_bytes())?;
        Ok(())
    }

    // -- Comments -----------------------------------------------------------

    /// Append a single JSON line to `comments.jsonl`.
    #[allow(dead_code)]
    pub fn append_comment(&self, json_line: &str) -> Result<()> {
        use std::fs::OpenOptions;
        use std::io::Write;

        let _guard = self.lock()?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.comments_path())
            .context("failed to open comments.jsonl for append")?;
        // Write payload + newline as a single buffer to keep each record atomic
        // even when multiple verso processes append concurrently.
        let record = format!("{}\n", json_line.trim_end_matches('\n'));
        file.write_all(record.as_bytes())
            .context("failed to append to comments.jsonl")
    }

    /// The comments and suggestions that came from another copy and were stored, but not
    /// re-anchored to HEAD yet: a pull or merge that can't move HEAD leaves them for the next
    /// time. Their stored state is for a HEAD of that copy (spec Section 14.10).
    ///
    /// The file is this copy's own, and isn't there if it has none. One that is in it without
    /// need only costs time.
    fn unfollowed_path(&self) -> PathBuf {
        self.verso_dir().join("unfollowed")
    }

    /// The IDs of the comments and suggestions that are still to be re-anchored from the
    /// revision their anchor is for, because they came from another copy.
    pub fn read_unfollowed(&self) -> Result<HashSet<String>> {
        let _guard = self.read_lock()?;
        match fs::read_to_string(self.unfollowed_path()) {
            Ok(ids) => Ok(ids.lines().map(str::to_string).collect()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashSet::new()),
            Err(e) => Err(anyhow::anyhow!(e).context("failed to read unfollowed")),
        }
    }

    /// Add to [`read_unfollowed`](Self::read_unfollowed). To be called before the records are
    /// stored, so that none is there without being in it.
    pub fn add_unfollowed<'a>(&self, ids: impl IntoIterator<Item = &'a str>) -> Result<()> {
        let _guard = self.lock()?;
        let mut all = self.read_unfollowed()?;
        let known = all.len();
        all.extend(ids.into_iter().map(str::to_string));
        if all.len() == known {
            return Ok(());
        }
        let mut lines: Vec<String> = all.into_iter().map(|id| id + "\n").collect();
        lines.sort();
        write_atomic(&self.unfollowed_path(), lines.concat().as_bytes())
            .context("failed to write unfollowed")
    }

    /// Empty [`read_unfollowed`](Self::read_unfollowed), once all are re-anchored to HEAD.
    pub fn clear_unfollowed(&self) -> Result<()> {
        let _guard = self.lock()?;
        match fs::remove_file(self.unfollowed_path()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(anyhow::anyhow!(e).context("failed to remove unfollowed"))
            }
            _ => Ok(()),
        }
    }

    /// Read `comments.jsonl` using last-record-wins per `id` field.
    /// Returns an empty vec if the file does not exist yet.
    pub fn read_comments(&self) -> Result<Vec<serde_json::Value>> {
        let _guard = self.read_lock()?;
        let path = self.comments_path();
        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(anyhow::anyhow!(e).context("failed to read comments.jsonl")),
        };
        if content.trim().is_empty() {
            return Ok(Vec::new());
        }

        let mut by_id: HashMap<String, serde_json::Value> = HashMap::new();
        let mut ordered_ids: Vec<String> = Vec::new();

        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let val: serde_json::Value =
                serde_json::from_str(line).context("invalid JSON in comments.jsonl")?;
            if let Some(id) = val.get("id").and_then(|v| v.as_str()) {
                let id = id.to_string();
                if !by_id.contains_key(&id) {
                    ordered_ids.push(id.clone());
                }
                by_id.insert(id, val);
            } else {
                // Lines without an id are kept but cannot be de-duplicated.
                let synthetic = format!("__no_id_{}", ordered_ids.len());
                ordered_ids.push(synthetic.clone());
                by_id.insert(synthetic, val);
            }
        }

        Ok(ordered_ids
            .into_iter()
            .filter_map(|id| by_id.remove(&id))
            .collect())
    }

    // -- Contributors -------------------------------------------------------

    /// Read `contributors.jsonl`, returning deduplicated contributors (last-record-wins per ID).
    /// An `agent` on an earlier record is kept if the last one has none.
    pub fn read_contributors(&self) -> Result<Vec<Contributor>> {
        let _guard = self.read_lock()?;
        let path = self.contributors_path();
        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(anyhow::anyhow!(e).context("failed to read contributors.jsonl")),
        };
        if content.trim().is_empty() {
            return Ok(Vec::new());
        }

        let mut by_id: HashMap<String, Contributor> = HashMap::new();
        let mut ordered_ids: Vec<String> = Vec::new();

        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let contributor: Contributor =
                serde_json::from_str(line).context("invalid JSON in contributors.jsonl")?;
            if !by_id.contains_key(&contributor.id) {
                ordered_ids.push(contributor.id.clone());
            }
            let contributor = match by_id.get(&contributor.id) {
                Some(earlier) => contributor.merged_with(earlier),
                None => contributor,
            };
            by_id.insert(contributor.id.clone(), contributor);
        }

        Ok(ordered_ids
            .into_iter()
            .filter_map(|id| by_id.remove(&id))
            .collect())
    }

    /// Append a contributor to `contributors.jsonl`. This can't clear an
    /// `agent` already recorded for the ID (see [`Self::read_contributors`]).
    pub fn append_contributor(&self, contributor: &Contributor) -> Result<()> {
        use std::fs::OpenOptions;
        use std::io::Write;

        let _guard = self.lock()?;
        let mut record =
            serde_json::to_string(contributor).context("failed to serialize contributor")?;
        // Single write_all for payload + newline; see `append_comment`.
        record.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.contributors_path())
            .context("failed to open contributors.jsonl for append")?;
        file.write_all(record.as_bytes())
            .context("failed to append to contributors.jsonl")
    }

    /// Write all contributors to `contributors.jsonl` (overwrite atomically).
    pub fn write_contributors(&self, contributors: &[Contributor]) -> Result<()> {
        let _guard = self.lock()?;
        let mut content = String::new();
        for c in contributors {
            let json = serde_json::to_string(c).context("failed to serialize contributor")?;
            content.push_str(&json);
            content.push('\n');
        }
        write_atomic(&self.contributors_path(), content.as_bytes())
            .context("failed to write contributors.jsonl")
    }

    /// Copy all objects from another store into this store.
    /// Skips objects that already exist locally (content-addressed, so
    /// identical hashes mean identical data).  Validates that each filename
    /// is a 64-character lowercase hex string and only copies regular files
    /// (no symlinks).  Hash integrity is enforced by `store_object`.
    pub fn copy_objects_from(&self, other: &Store) -> Result<()> {
        let src_dir = other.objects_dir();
        let entries = fs::read_dir(&src_dir)
            .with_context(|| format!("failed to read objects from {}", src_dir.display()))?;
        for entry in entries {
            let entry = entry?;
            let name = match entry.file_name().to_str() {
                Some(s) => s.to_string(),
                None => continue, // skip non-UTF-8 filenames
            };
            if !is_valid_object_name(&name) {
                continue;
            }
            if self.object_exists(&name) {
                continue;
            }
            // Only copy regular, non-symlink files to avoid following symlinks
            // or reading special files (devices, FIFOs, etc.).
            let file_type = entry
                .file_type()
                .with_context(|| format!("failed to get file type for object {}", name))?;
            if !file_type.is_file() {
                continue;
            }
            let path = entry.path();
            let data = fs::read(&path)
                .with_context(|| format!("failed to read object file {}", path.display()))?;
            self.store_object(&name, &data)
                .with_context(|| format!("object {} is corrupt in source store", name))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn tmp_dir() -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("verso_test_{}_{}", std::process::id(), n));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn contributors_without_agent_round_trip_unchanged() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "doc").unwrap();
        let line =
            "{\"id\":\"ff8d9819fc0e12bf\",\"name\":\"Alice\",\"email\":\"alice@example.com\"}\n";
        fs::write(store.contributors_path(), line).unwrap();
        let all = store.read_contributors().unwrap();
        store.write_contributors(&all).unwrap();
        assert_eq!(fs::read_to_string(store.contributors_path()).unwrap(), line);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A tool that doesn't know `agent` appends the record without it.
    #[test]
    fn a_later_record_without_agent_keeps_it() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "doc").unwrap();
        let mut alice = Contributor {
            id: "fa72eac7a672613c".to_string(),
            name: "Alice".to_string(),
            email: "alice@example.com".to_string(),
            agent: Some("claude".to_string()),
        };
        store.append_contributor(&alice).unwrap();
        alice.name = "Alice L.".to_string();
        alice.agent = None;
        store.append_contributor(&alice).unwrap();
        alice.agent = Some("claude".to_string());
        assert_eq!(store.read_contributors().unwrap(), [alice]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_init_and_open() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        assert!(store.verso_dir().is_dir());
        assert!(store.verso_dir().join("objects").is_dir());
        assert!(store.verso_dir().join("asset-blobs").is_dir());
        assert_eq!(store.read_head().unwrap(), None);

        // open_for_file should find it.
        let file_path = dir.join("document.md");
        let store2 = Store::open_for_file(&file_path).unwrap();
        assert_eq!(store2.root, store.root);
        assert_eq!(store2.stem, "document");

        // Double-init should fail.
        assert!(Store::init(&dir, "document").is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Another process creates the store while this one is about to.
    #[test]
    fn test_init_leaves_a_store_created_meanwhile_alone() {
        let dir = tmp_dir();
        let verso_dir = dir.join(".verso.document");
        let error = Store::init_with(&dir, "document", || {
            assert!(!verso_dir.exists(), "visible before it is complete");
            let other = Store::init(&dir, "document").unwrap();
            other.write_head("theirs").unwrap();
        })
        .unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        assert_eq!(store.read_head().unwrap().as_deref(), Some("theirs"));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_init_custom_stem() {
        let dir = tmp_dir();
        let _store = Store::init(&dir, "paper").unwrap();
        assert!(dir.join(".verso.paper").is_dir());
        assert!(dir.join("paper.md").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_head_read_write() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        assert_eq!(store.read_head().unwrap(), None);
        store.write_head("abc123").unwrap();
        assert_eq!(store.read_head().unwrap(), Some("abc123".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_object_store_read() {
        use sha2::{Digest, Sha256};

        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        let hash = hex::encode(Sha256::digest(b"hello"));
        store.store_object(&hash, b"hello").unwrap();
        assert!(store.object_exists(&hash));
        assert!(!store.object_exists("missing"));
        assert_eq!(store.read_object(&hash).unwrap(), b"hello");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_store_object_rejects_invalid_hash_format() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        for bad in &[
            "../evil",
            "",
            "short",
            "UPPERCASE64CHARSHASHXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX",
        ] {
            let err = store.store_object(bad, b"data").unwrap_err();
            assert!(
                err.to_string().contains("invalid object hash"),
                "expected invalid-hash error for {:?}, got: {err}",
                bad
            );
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_store_object_rejects_hash_mismatch() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        let err = store
            .store_object(
                "0000000000000000000000000000000000000000000000000000000000000000",
                b"hello",
            )
            .unwrap_err();
        assert!(err.to_string().contains("hash mismatch"), "got: {err}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_store_object_rejects_tampered_revision() {
        use crate::objects::{compute_contributor_id, Revision};

        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();

        // Build a valid revision to get a real rev_id.
        let contributor = compute_contributor_id("test@example.com");
        let rev = Revision {
            rev_id: String::new(),
            parents: vec![],
            contributor: contributor.clone(),
            message: Some("test".to_string()),
            content_hash: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                .to_string(),
            assets: vec![],
            created_at: "2026-01-01T00:00:00Z".to_string(),
            session: None,
        };
        let storage = rev.to_storage_format();
        let real_rev = Revision::from_storage_format(&storage).unwrap();
        let real_id = real_rev.rev_id.clone();

        // Attempt to store tampered bytes under the real ID.
        let tampered = format!("verso-rev-v1\ncontributor:{contributor}\nmessage:TAMPERED\ncontent-hash:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\ncreated-at:2026-01-01T00:00:00Z\n");
        let err = store
            .store_object(&real_id, tampered.as_bytes())
            .unwrap_err();
        assert!(err.to_string().contains("hash mismatch"), "got: {err}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_store_object_content_blob_with_revision_header() {
        use sha2::{Digest, Sha256};

        // A content blob whose first line is "verso-rev-v1" should be stored
        // successfully via SHA256 validation (fallback from the revision path).
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        let data = b"verso-rev-v1\nnot-a-valid-revision-body\n";
        let hash = hex::encode(Sha256::digest(data));
        store.store_object(&hash, data).unwrap();
        assert_eq!(store.read_object(&hash).unwrap(), data);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_working_copy() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        store.overwrite_working_copy("# Hello\n").unwrap();
        assert_eq!(store.read_working_copy().unwrap(), "# Hello\n");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_auto_push_is_kept_and_a_remotes_own_wins() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "doc").unwrap();
        let path = store.verso_dir().join("config.toml");
        assert!(store.read_config().unwrap().auto_push("origin"));
        assert!(!fs::read_to_string(&path).unwrap().contains("sync"));

        let text = "spec_version = \"1.0\"\n[sync]\nauto_push = false\n[remotes]\n\
                    a = { url = \"https://a\" }\nb = { url = \"https://b\", auto_push = true }\n";
        fs::write(&path, text).unwrap();
        // Rewriting the file for another reason must not turn it back on.
        store.write_config(&store.read_config().unwrap()).unwrap();
        let config = store.read_config().unwrap();
        assert!(!config.auto_push("a"));
        assert!(config.auto_push("b"));
        assert!(!config.auto_push("unknown"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_the_exclusion_is_kept_when_the_config_is_rewritten() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "doc").unwrap();
        assert_eq!(store.read_config().unwrap().sync.excluded, None);
        for excluded in [true, false] {
            store.set_excluded(excluded).unwrap();
            store.write_config(&store.read_config().unwrap()).unwrap();
            let sync = store.read_config().unwrap().sync;
            assert_eq!((sync.excluded, sync.auto_push), (Some(excluded), None));
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_excluding_keeps_settings_it_does_not_know() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "doc").unwrap();
        let text = "spec_version = \"1.0\"\n[defaults]\nmessage_required = false\n\
                    [sync]\nauto_push = false\nother = 1\n[x-team]\nowner = \"docs\"\n";
        fs::write(store.config_path(), text).unwrap();
        store.set_excluded(true).unwrap();
        let mut expected: toml::Table = toml::from_str(text).unwrap();
        let sync = expected["sync"].as_table_mut().unwrap();
        sync.insert("excluded".into(), true.into());
        let written = fs::read_to_string(store.config_path()).unwrap();
        assert_eq!(toml::from_str::<toml::Table>(&written).unwrap(), expected);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_config_round_trip() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        let mut config = store.read_config().unwrap();
        config.author = Some(AuthorConfig {
            name: "Test".to_string(),
            email: "test@test.com".to_string(),
        });
        store.write_config(&config).unwrap();
        let config2 = store.read_config().unwrap();
        assert_eq!(config2.author.unwrap().name, "Test");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comments_last_wins() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        store
            .append_comment(r#"{"id":"c1","text":"first"}"#)
            .unwrap();
        store
            .append_comment(r#"{"id":"c2","text":"other"}"#)
            .unwrap();
        store
            .append_comment(r#"{"id":"c1","text":"updated"}"#)
            .unwrap();

        let comments = store.read_comments().unwrap();
        assert_eq!(comments.len(), 2);
        let c1 = comments.iter().find(|c| c["id"] == "c1").unwrap();
        assert_eq!(c1["text"], "updated");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_open_for_file_no_walkup() {
        let dir = tmp_dir();
        Store::init(&dir, "document").unwrap();
        // open_for_file should NOT walk up - file must be co-located
        let sub = dir.join("subdir");
        fs::create_dir_all(&sub).unwrap();
        let sub_file = sub.join("document.md");
        fs::write(&sub_file, "").unwrap();
        // Should fail because .verso.document/ is not in sub/
        assert!(Store::open_for_file(&sub_file).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_copy_objects_from_rejects_tampered_revision() {
        use crate::objects::{compute_contributor_id, Revision};

        let src_dir = tmp_dir();
        let dst_dir = tmp_dir();
        let src = Store::init(&src_dir, "document").unwrap();
        let dst = Store::init(&dst_dir, "document").unwrap();

        // Build a valid revision.
        let contributor = compute_contributor_id("test@example.com");
        let rev = Revision {
            rev_id: String::new(),
            parents: vec![],
            contributor: contributor.clone(),
            message: Some("test".to_string()),
            content_hash: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                .to_string(),
            assets: vec![],
            created_at: "2026-01-01T00:00:00Z".to_string(),
            session: None,
        };
        // Compute the real ID by parsing the storage format.
        let storage = rev.to_storage_format();
        let real_rev = Revision::from_storage_format(&storage).unwrap();
        let real_id = real_rev.rev_id.clone();

        // Write tampered data directly to the filesystem (bypassing store_object's
        // integrity check) to simulate a corrupt source store.
        let tampered = format!("verso-rev-v1\ncontributor:{contributor}\nmessage:TAMPERED\ncontent-hash:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\ncreated-at:2026-01-01T00:00:00Z\n");
        fs::write(src.object_path(&real_id), tampered.as_bytes()).unwrap();

        let err = dst.copy_objects_from(&src).unwrap_err();
        assert!(
            err.to_string().contains("corrupt in source store"),
            "expected source-store corruption error, got: {err}"
        );

        fs::remove_dir_all(&src_dir).unwrap();
        fs::remove_dir_all(&dst_dir).unwrap();
    }

    #[test]
    fn test_copy_objects_from_accepts_valid_revision() {
        use crate::objects::{compute_contributor_id, Revision};

        let src_dir = tmp_dir();
        let dst_dir = tmp_dir();
        let src = Store::init(&src_dir, "document").unwrap();
        let dst = Store::init(&dst_dir, "document").unwrap();

        let contributor = compute_contributor_id("test@example.com");
        let rev = Revision {
            rev_id: String::new(),
            parents: vec![],
            contributor,
            message: Some("test".to_string()),
            content_hash: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                .to_string(),
            assets: vec![],
            created_at: "2026-01-01T00:00:00Z".to_string(),
            session: None,
        };
        let storage = rev.to_storage_format();
        let real_rev = Revision::from_storage_format(&storage).unwrap();
        src.store_revision(&real_rev).unwrap();

        dst.copy_objects_from(&src).unwrap();
        assert!(dst.object_exists(&real_rev.rev_id));

        fs::remove_dir_all(&src_dir).unwrap();
        fs::remove_dir_all(&dst_dir).unwrap();
    }

    #[test]
    fn test_open_for_file_legacy_error() {
        let dir = tmp_dir();
        // Create a legacy .verso/ store
        fs::create_dir_all(dir.join(".verso")).unwrap();
        let file_path = dir.join("document.md");
        fs::write(&file_path, "").unwrap();
        let err = Store::open_for_file(&file_path).unwrap_err();
        assert!(err.to_string().contains("verso migrate"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_list_asset_blob_hashes_empty_before_any_blob() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        assert_eq!(
            store.list_asset_blob_hashes().unwrap(),
            Vec::<String>::new()
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_asset_blob_lifecycle() {
        use sha2::{Digest, Sha256};

        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        let data = b"asset bytes";
        let hash = hex::encode(Sha256::digest(data));
        store.store_asset_blob(&hash, data).unwrap();

        assert!(store.asset_blob_exists(&hash));
        assert_eq!(store.list_asset_blob_hashes().unwrap(), vec![hash.clone()]);
        assert_eq!(store.asset_blob_size(&hash).unwrap(), data.len() as u64);

        let freed = store.delete_asset_blob(&hash).unwrap();
        assert_eq!(freed, data.len() as u64);
        assert!(!store.asset_blob_exists(&hash));
        assert_eq!(
            store.list_asset_blob_hashes().unwrap(),
            Vec::<String>::new()
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_store_asset_blob_creates_missing_dir() {
        use sha2::{Digest, Sha256};

        // A store cloned from git lacks the (untracked) empty asset-blobs/.
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        fs::remove_dir(store.asset_blobs_dir()).unwrap();
        assert_eq!(
            store.list_asset_blob_hashes().unwrap(),
            Vec::<String>::new()
        );

        let data = b"asset bytes";
        let hash = hex::encode(Sha256::digest(data));
        store.store_asset_blob(&hash, data).unwrap();
        assert!(store.asset_blob_exists(&hash));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_delete_asset_blob_missing_errors() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        let err = store
            .delete_asset_blob("0000000000000000000000000000000000000000000000000000000000000000")
            .unwrap_err();
        assert!(err.to_string().contains("not found"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_remove_asset_blob_deletes_without_size_lookup() {
        use sha2::{Digest, Sha256};

        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        let data = b"asset bytes";
        let hash = hex::encode(Sha256::digest(data));
        store.store_asset_blob(&hash, data).unwrap();

        store.remove_asset_blob(&hash).unwrap();
        assert!(!store.asset_blob_exists(&hash));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_remove_asset_blob_missing_errors() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        let err = store
            .remove_asset_blob("0000000000000000000000000000000000000000000000000000000000000000")
            .unwrap_err();
        assert!(err.to_string().contains("failed to delete"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_asset_blob_apis_reject_path_traversal_hash() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();

        // A file that a traversal-vulnerable path.join could reach from
        // asset-blobs/.
        fs::write(dir.join(".verso.document/config.toml"), "sentinel").unwrap();

        let traversal = "../config.toml";
        assert!(!store.asset_blob_exists(traversal));
        assert!(store.asset_blob_size(traversal).is_err());
        assert!(store.delete_asset_blob(traversal).is_err());
        assert!(store.remove_asset_blob(traversal).is_err());

        // The file must survive untouched.
        assert_eq!(
            fs::read_to_string(dir.join(".verso.document/config.toml")).unwrap(),
            "sentinel"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_directory_named_like_a_hash_is_not_an_asset_blob() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();

        let blobs_dir = dir.join(".verso.document/asset-blobs");
        fs::create_dir_all(&blobs_dir).unwrap();
        // A directory whose name happens to look like a valid hash (e.g. a
        // corrupted store) must not be reported as a blob.
        let fake_hash = "a".repeat(64);
        fs::create_dir_all(blobs_dir.join(&fake_hash)).unwrap();

        assert_eq!(
            store.list_asset_blob_hashes().unwrap(),
            Vec::<String>::new()
        );
        assert!(!store.asset_blob_exists(&fake_hash));

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Concurrent appenders must never interleave a record with another
    /// record's newline. Each append is one `write_all`.
    #[test]
    fn test_concurrent_appends_keep_lines_intact() {
        use std::sync::{Arc, Barrier};

        const THREADS: usize = 8;
        const PER_THREAD: usize = 500;

        let dir = tmp_dir();
        let store = Arc::new(Store::init(&dir, "document").unwrap());
        let barrier = Arc::new(Barrier::new(THREADS));
        let padding = "x".repeat(200);

        let handles: Vec<_> = (0..THREADS)
            .map(|t| {
                let store = Arc::clone(&store);
                let barrier = Arc::clone(&barrier);
                let padding = padding.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    for i in 0..PER_THREAD {
                        let id = format!("t{}-{}", t, i);
                        let line = serde_json::json!({ "id": id, "body": padding }).to_string();
                        store.append_comment(&line).unwrap();
                        store
                            .append_contributor(&Contributor {
                                id,
                                name: padding.clone(),
                                email: "a@example.com".to_string(),
                                agent: None,
                            })
                            .unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let expected = THREADS * PER_THREAD;
        for path in [store.comments_path(), store.contributors_path()] {
            let content = fs::read_to_string(&path).unwrap();
            let lines: Vec<&str> = content.lines().collect();
            let invalid = lines
                .iter()
                .filter(|l| serde_json::from_str::<serde_json::Value>(l).is_err())
                .count();
            assert_eq!(
                invalid,
                0,
                "{} has {} invalid lines",
                path.display(),
                invalid
            );
            assert_eq!(lines.len(), expected, "{} line count", path.display());
        }
        assert_eq!(store.read_comments().unwrap().len(), expected);
        assert_eq!(store.read_contributors().unwrap().len(), expected);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_store_lock_reentrant_same_thread_and_excludes_other_thread() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();

        let outer = store.lock().unwrap();
        {
            let _inner = store.lock().unwrap();
            // Nested operations on the same thread re-enter cleanly.
            store.write_head("rev1").unwrap();
            assert_eq!(store.read_head().unwrap().as_deref(), Some("rev1"));
        }

        // After dropping the inner guard, the outer guard still holds the OS lock.
        let dir_clone = dir.clone();
        let err = std::thread::spawn(move || {
            let s = Store {
                root: dir_clone,
                stem: "document".to_string(),
            };
            s.lock_with_timeout(Duration::from_millis(60)).unwrap_err()
        })
        .join()
        .unwrap();

        let io_err = err
            .downcast_ref::<std::io::Error>()
            .expect("timeout should wrap io::Error");
        assert_eq!(io_err.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            err.to_string().contains("lock"),
            "error should name lock path: {err}"
        );

        drop(outer);

        // Once the outer guard drops, another thread can acquire the lock.
        let dir_clone = dir.clone();
        std::thread::spawn(move || {
            let s = Store {
                root: dir_clone,
                stem: "document".to_string(),
            };
            let _g = s.lock_with_timeout(Duration::from_secs(2)).unwrap();
            s.write_head("rev2").unwrap();
        })
        .join()
        .unwrap();

        assert_eq!(store.read_head().unwrap().as_deref(), Some("rev2"));
        fs::remove_dir_all(&dir).unwrap();
    }

    std::thread_local! {
        /// Told each time this thread is about to sleep while it waits for a
        /// lock, so with the lock file open or just found to be replaced.
        static ON_LOCK_WAIT: std::cell::RefCell<Option<std::sync::mpsc::Sender<()>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn report_lock_wait() {
        ON_LOCK_WAIT.with_borrow(|waits| {
            // Fails once the test has heard enough.
            waits.as_ref().map(|waits| waits.send(()));
        });
    }

    /// As `unpack --force` does while another process waits for the lock.
    #[cfg(unix)]
    #[test]
    fn test_waiting_for_a_lock_ends_with_that_of_the_store_now_at_the_path() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        let away = dir.join("away");
        type Lock = fn(&Store) -> Result<Option<FileLockGuard>>;
        let locks: [Lock; 2] = [|s| s.lock().map(Some), Store::read_lock];
        for lock in locks {
            let new = Store::init(&dir.join("new"), "document").unwrap();
            // With a lock file, so that it is a matter of which file it is.
            drop(new.lock().unwrap());
            let old = store.lock().unwrap();
            let (waits, is_waiting) = std::sync::mpsc::channel();
            std::thread::scope(|s| {
                let (store, lock) = (&store, &lock);
                let waiter = s.spawn(move || {
                    ON_LOCK_WAIT.set(Some(waits));
                    let _guard = lock(store).unwrap().unwrap();
                    store.write_head("rev1").unwrap();
                    let new_file = fs::File::open(store.lock_path()).unwrap();
                    assert!(new_file.try_lock().is_err(), "not the new store's lock");
                });
                is_waiting.recv().unwrap();
                fs::rename(store.verso_dir(), &away).unwrap();
                fs::rename(new.verso_dir(), store.verso_dir()).unwrap();
                drop(old);
                waiter.join().unwrap();
            });
            assert_eq!(store.read_head().unwrap().as_deref(), Some("rev1"));
            fs::remove_dir_all(&away).unwrap();
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_a_lock_can_follow_its_store_to_another_path() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        let staged = Store::init(&dir.join("staged"), "document").unwrap();
        let is_free = |path: &Path| fs::File::open(path).unwrap().try_lock().is_ok();
        let old = store.lock().unwrap();
        let away = dir.join("away");

        let guard = staged.lock().unwrap();
        fs::rename(store.verso_dir(), &away).unwrap();
        fs::rename(staged.verso_dir(), store.verso_dir()).unwrap();
        drop(old);
        let guard = guard.moved_to(&store.lock_path()).unwrap();
        assert!(is_free(&away.join("lock")));
        assert!(!is_free(&store.lock_path()));

        // Nested acquisitions find it at the new path.
        drop(store.lock_with_timeout(Duration::ZERO).unwrap());
        assert!(!is_free(&store.lock_path()));
        // And not at the old one, where there can be another store.
        let other = Store::init(&dir.join("staged"), "document").unwrap();
        let other_guard = other.lock().unwrap();
        assert!(!is_free(&other.lock_path()));
        drop(other_guard);

        drop(guard);
        assert!(is_free(&store.lock_path()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_a_lock_does_not_follow_to_a_path_it_is_not_at() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        let other = Store::init(&dir, "other").unwrap();
        let is_free = |path: &Path| fs::File::open(path).unwrap().try_lock().is_ok();
        drop(other.lock().unwrap());

        let guard = store.lock().unwrap();
        let err = guard.moved_to(&other.lock_path()).unwrap_err();
        assert!(err.to_string().contains("is not at"), "{err}");
        assert!(is_free(&store.lock_path()));

        let outer = store.lock().unwrap();
        let nested = store.lock().unwrap();
        let err = nested.moved_to(&other.lock_path()).unwrap_err();
        assert!(err.to_string().contains("more than once"), "{err}");
        // The other guard still holds it.
        assert!(!is_free(&store.lock_path()));
        drop(outer);
        assert!(is_free(&store.lock_path()));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The same with nothing put in its place.
    #[cfg(unix)]
    #[test]
    fn test_waiting_for_the_lock_of_a_store_that_goes_away_fails() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        let guard = store.lock().unwrap();
        let (waits, is_waiting) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            let store = &store;
            let waiter = s.spawn(move || {
                ON_LOCK_WAIT.set(Some(waits));
                store.lock_with_timeout(Duration::from_secs(30)).map(drop)
            });
            is_waiting.recv().unwrap();
            fs::rename(store.verso_dir(), dir.join("away")).unwrap();
            drop(guard);
            let err = waiter.join().unwrap().unwrap_err();
            assert!(
                err.to_string().contains("failed to open lock file"),
                "{err}"
            );
        });
        fs::remove_dir_all(&dir).unwrap();
    }

    /// verso-cli's tests take anything faster than their copy of the default,
    /// `FULL_LOCK_WAIT`, as proof that a held lock wasn't waited for.
    #[test]
    fn test_default_lock_timeout_is_not_below_the_copy_in_verso_cli() {
        const { assert!(DEFAULT_LOCK_TIMEOUT_SECS >= 30) };
    }

    #[test]
    fn test_lock_stores_canonical_order_avoids_deadlock() {
        let dir = tmp_dir();
        let alpha = Store::init(&dir, "alpha").unwrap();
        let beta = Store::init(&dir, "beta").unwrap();

        // Both threads start each round together, so every round is a chance to
        // deadlock, and neither waits for more than one turn of the other: the
        // lock timeout is the production one, and fsyncs are slow under load.
        for _ in 0..10 {
            let barrier = std::sync::Barrier::new(2);
            let lock_and_write = |first: &Store, second: &Store| {
                barrier.wait();
                let _g = lock_stores(first, second).unwrap();
                first.write_head("a").unwrap();
                second.write_head("b").unwrap();
            };
            std::thread::scope(|s| {
                s.spawn(|| lock_and_write(&alpha, &beta));
                s.spawn(|| lock_and_write(&beta, &alpha));
            });
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_concurrent_working_copy_and_head_writes_stay_consistent() {
        // Far above the production timeout: on a loaded machine slow fsyncs can
        // keep a thread waiting past 30s. The nested locks taken by the calls
        // below re-enter this one, so they never wait.
        const LOCK_TIMEOUT: Duration = Duration::from_secs(600);

        let dir = tmp_dir();
        let _store = Store::init(&dir, "doc").unwrap();

        let mut handles = Vec::new();
        for t in 0..4 {
            let d = dir.clone();
            handles.push(std::thread::spawn(move || {
                let s = Store {
                    root: d,
                    stem: "doc".to_string(),
                };
                for i in 0..10 {
                    let _g = s.lock_with_timeout(LOCK_TIMEOUT).unwrap();
                    let rev = format!("rev-{t}-{i}");
                    let body = format!("# Body {rev}\n");
                    s.write_head(&rev).unwrap();
                    s.overwrite_working_copy(&body).unwrap();
                    assert_eq!(s.read_head().unwrap().as_deref(), Some(rev.as_str()));
                    assert_eq!(s.read_working_copy().unwrap(), body);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        // Atomic writes must leave no temp files behind.
        for entry in fs::read_dir(&dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.contains(".verso-tmp-"),
                "stray temp file left behind: {name}"
            );
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    fn tmp_files(dir: &Path) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .filter(|e| {
                let name = e.as_ref().unwrap().file_name();
                name.to_string_lossy().starts_with(".verso-tmp-")
            })
            .count()
    }

    #[test]
    fn test_replace_working_copy_keeps_outside_edits() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "doc").unwrap();
        let wc = store.working_copy_path();
        let changed = |r: Result<()>| r.unwrap_err().is::<WorkingCopyChanged>();

        fs::write(&wc, "read\n").unwrap();
        store.replace_working_copy(Some("read\n"), "new\n").unwrap();
        assert_eq!(fs::read_to_string(&wc).unwrap(), "new\n");

        // Changed before the call.
        assert!(changed(store.replace_working_copy(Some("read\n"), "x\n")));
        assert_eq!(fs::read_to_string(&wc).unwrap(), "new\n");

        // Changed after the temporary file was written.
        let edit = || fs::write(&wc, "outside\n").unwrap();
        assert!(changed(store.replace_working_copy_with(
            Some("new\n"),
            "x\n",
            edit
        )));
        assert_eq!(fs::read_to_string(&wc).unwrap(), "outside\n");

        // Deleted, then created, meanwhile.
        let delete = || fs::remove_file(&wc).unwrap();
        assert!(changed(store.replace_working_copy_with(
            Some("outside\n"),
            "x\n",
            delete
        )));
        assert!(!wc.exists());
        assert!(changed(store.replace_working_copy_with(None, "x\n", edit)));
        assert_eq!(fs::read_to_string(&wc).unwrap(), "outside\n");

        // No file, as the caller saw: it is created.
        fs::remove_file(&wc).unwrap();
        assert_eq!(store.read_working_copy_if_exists().unwrap(), None);
        store.replace_working_copy(None, "made\n").unwrap();
        assert_eq!(
            store.read_working_copy_if_exists().unwrap().as_deref(),
            Some("made\n")
        );
        assert_eq!(tmp_files(&dir), 0, "refused writes leave no temp files");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_replace_working_copy_skips_unchanged_content() {
        use std::os::unix::fs::MetadataExt;

        let dir = tmp_dir();
        let store = Store::init(&dir, "doc").unwrap();
        let wc = store.working_copy_path();
        fs::write(&wc, "same\n").unwrap();
        let before = fs::metadata(&wc).unwrap();
        store
            .replace_working_copy(Some("same\n"), "same\n")
            .unwrap();
        let after = fs::metadata(&wc).unwrap();
        // A rename would have given the path another inode.
        assert_eq!(before.ino(), after.ino());
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_overwrite_working_copy_preserves_permissions_and_symlink() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tmp_dir();
        let store = Store::init(&dir, "doc").unwrap();
        let wc = store.working_copy_path();
        fs::set_permissions(&wc, fs::Permissions::from_mode(0o600)).unwrap();

        store.overwrite_working_copy("# Secret\n").unwrap();
        let mode = fs::metadata(&wc).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "permissions should stay 0600");

        // Symlinked working copy: atomic write updates the target, keeping the symlink.
        let target_dir = tmp_dir();
        let target = target_dir.join("far.md");
        fs::write(&target, "# Original\n").unwrap();
        fs::remove_file(&wc).unwrap();
        std::os::unix::fs::symlink(&target, &wc).unwrap();

        store.overwrite_working_copy("# Updated\n").unwrap();
        assert!(
            fs::symlink_metadata(&wc).unwrap().file_type().is_symlink(),
            "working copy symlink should be preserved"
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "# Updated\n");

        // Dangling symlink: neither the target is created nor the link replaced.
        fs::remove_file(&target).unwrap();
        assert!(store.overwrite_working_copy("# Recreated\n").is_err());
        assert!(store.replace_working_copy(None, "# Recreated\n").is_err());
        assert!(store.check_working_copy_link().is_err());
        assert!(fs::symlink_metadata(&wc).unwrap().file_type().is_symlink());
        assert!(!target.exists());
        fs::remove_dir_all(store.verso_dir()).unwrap();
        assert!(Store::init(&dir, "doc").is_err());
        assert!(!target.exists() && !store.verso_dir().exists());
        fs::remove_file(&wc).unwrap();
        let store = Store::init(&dir, "doc").unwrap();

        // The real file's name decides, and not what it holds or where it is.
        let hidden_dir = target_dir.join(".notes");
        fs::create_dir(&hidden_dir).unwrap();
        for (target, is_ok) in [
            (target_dir.join("profile"), false),
            (target_dir.join(".notes.md"), false),
            (target_dir.join("notes.txt"), false),
            (target.clone(), true),
            (hidden_dir.join("a.MarkDown"), true),
        ] {
            for text in ["", "# Known\n"] {
                fs::write(&target, text).unwrap();
                fs::remove_file(&wc).unwrap();
                std::os::unix::fs::symlink(&target, &wc).unwrap();
                let read = store.read_working_copy();
                assert_eq!(read.is_ok(), is_ok, "{}", target.display());
                assert_eq!(store.read_working_copy_if_exists().is_ok(), is_ok);
                let result = store.replace_working_copy(Some(text), "# New\n");
                assert_eq!(result.is_ok(), is_ok, "{}", target.display());
                let expected = if is_ok { "# New\n" } else { text };
                assert_eq!(fs::read_to_string(&target).unwrap(), expected);
                assert_eq!(store.overwrite_working_copy("# Set\n").is_ok(), is_ok);
            }
        }

        // Symlink loop: fails with an error instead of replacing the symlink.
        let loop_a = target_dir.join("loop_a.md");
        let loop_b = target_dir.join("loop_b.md");
        std::os::unix::fs::symlink(&loop_b, &loop_a).unwrap();
        std::os::unix::fs::symlink(&loop_a, &loop_b).unwrap();
        fs::remove_file(&wc).unwrap();
        std::os::unix::fs::symlink(&loop_a, &wc).unwrap();
        assert!(store.overwrite_working_copy("# Loop\n").is_err());
        assert!(
            fs::symlink_metadata(&wc).unwrap().file_type().is_symlink(),
            "looping symlink must not be replaced"
        );

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&target_dir).unwrap();
    }

    /// A link that appears after the store was opened, as in a synced folder.
    #[cfg(unix)]
    #[test]
    fn test_an_open_store_does_not_follow_a_new_link() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "doc").unwrap();
        let contributor = contributor_for("A".into(), "a@example.com".into(), None);
        for name in ["comments.jsonl", "contributors.jsonl", "lock", "HEAD"] {
            let path = store.verso_dir().join(name);
            let _ = fs::remove_file(&path);
            std::os::unix::fs::symlink("../elsewhere", &path).unwrap();
            assert!(store.append_comment("{}").is_err(), "{name}");
            assert!(store.append_contributor(&contributor).is_err(), "{name}");
            assert!(store.write_head("null").is_err(), "{name}");
            assert!(store.set_excluded(true).is_err(), "{name}");
            assert!(store.read_comments().is_err(), "{name}");
            assert!(!dir.join("elsewhere").exists(), "{name}");
            fs::remove_file(&path).unwrap();
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_lock_write_and_read_allows_readonly_source() {
        use std::os::unix::fs::PermissionsExt;

        let dir_dst = tmp_dir();
        let dir_src = tmp_dir();
        let dst = Store::init(&dir_dst, "dst").unwrap();
        let src = Store::init(&dir_src, "src").unwrap();
        // Make source .verso.src read-only with no pre-existing lock file.
        let src_verso = src.verso_dir();
        fs::set_permissions(&src_verso, fs::Permissions::from_mode(0o555)).unwrap();

        let res = lock_write_and_read(&dst, &src);

        // Restore permissions before asserting so cleanup always succeeds.
        fs::set_permissions(&src_verso, fs::Permissions::from_mode(0o755)).unwrap();
        let (_gw, gr) = res.expect("lock_write_and_read should allow a read-only source store");
        assert!(gr.is_none());

        fs::remove_dir_all(&dir_dst).unwrap();
        fs::remove_dir_all(&dir_src).unwrap();
    }
}
