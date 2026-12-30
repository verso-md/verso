//! Full-text search over the working copies of local documents.
//!
//! The index is a disposable cache in `<state_dir>/search/`:
//!
//! ```text
//! search.lock       held while updating the index; never deleted
//! v<N>/             data for SCHEMA_VERSION N
//!   manifest.json   what the index holds of each document
//!   lexical/        the Tantivy index
//! ```
//!
//! Each search first brings the index up to date with the files, taking the lock
//! only if something changed. When another process keeps it, the search uses the
//! last committed state instead, or waits if that has none of the documents yet.

mod address;
mod chunker;
pub mod command;
mod lexical;
mod manifest;
mod snippet;

use std::collections::BTreeSet;
use std::fs::{File, TryLockError};
use std::ops::Range;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tantivy::TantivyError;

use crate::home;
use lexical::{LexicalIndex, Snapshot};
use manifest::{Change, DocEntry, Manifest};

/// Bump when the Tantivy schema, the manifest or the way documents are split
/// into sections changes. The index is then built again in a new directory.
const SCHEMA_VERSION: u32 = 2;

/// How long to wait for another process that updates the index before searching
/// its last commit. Enough for the update after an edit.
const UPDATE_WAIT: Duration = Duration::from_millis(250);

/// How long to wait for another process if the index has none of the searched
/// documents yet. Hundreds of documents take well under a second.
const FIRST_INDEX_WAIT: Duration = Duration::from_secs(30);

/// How long a search may take before it says that it is waiting.
const SILENT_WAIT: Duration = Duration::from_secs(1);

const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Debug, Clone)]
pub struct SearchOptions {
    /// `None` only brings the index up to date.
    pub query: Option<String>,
    /// The documents to search. Other documents in the index are neither
    /// returned nor removed.
    pub paths: Vec<PathBuf>,
    /// Maximum number of documents to return.
    pub limit: usize,
    /// Edit distance (0 to 2) allowed for unquoted words of at least four
    /// characters that aren't in any of the documents.
    pub fuzzy: u8,
    /// Index every document again, changed or not.
    pub reindex: bool,
}

#[derive(Debug)]
pub struct SearchOutcome {
    /// Best first.
    pub results: Vec<SearchResult>,
    pub freshness: Freshness,
    /// Documents that exist but couldn't be read. Results for them, if any,
    /// are from when they last could.
    pub unreadable: Vec<String>,
}

/// How current the searched index was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// Up to date with the files.
    Synced,
    /// The last committed state: another process is updating the index.
    Snapshot,
}

impl Freshness {
    /// A line for the user when the results may be missing something.
    pub fn note(self) -> Option<&'static str> {
        match self {
            Self::Synced => None,
            Self::Snapshot => Some(
                "note: search index is being updated by another process; results may be out of date",
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchResult {
    /// Normalized path, as in the document index.
    pub path: String,
    pub slug: String,
    pub title: String,
    /// Comparable only between results of one search, and in one with a typo
    /// not what decides the order alone. `None` for a document found by its ID
    /// or URL.
    pub score: Option<f32>,
    /// The best matching sections, best first. Never empty.
    pub sections: Vec<SectionHit>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionHit {
    /// Headings leading to the section, joined with ` > `. Empty for text
    /// directly under the title, and when no section matched but the title,
    /// slug or path did.
    pub heading: String,
    pub heading_slug: Option<String>,
    /// 1-based source lines of the section.
    pub line_start: usize,
    pub line_end: usize,
    /// 1-based source line of the match, or `line_start` if the match isn't
    /// in the section's text.
    pub line: usize,
    pub snippet: String,
    /// Byte ranges of the matches in `snippet`.
    pub highlights: Vec<Range<usize>>,
}

/// Search in the user's state directory. File and index access happens on
/// the blocking thread pool, where `on_wait` is called if the search has to wait
/// for another process for longer than a moment.
pub async fn search(
    options: SearchOptions,
    on_wait: impl Fn() + Send + 'static,
) -> Result<SearchOutcome> {
    let root = home::search_dir().context("no home directory (set HOME or VERSO_HOME)")?;
    tokio::task::spawn_blocking(move || search_in(&root, &options, FIRST_INDEX_WAIT, &on_wait))
        .await
        .context("the search task failed")?
}

/// The paths of all documents in the index.
fn indexed_documents() -> Result<Vec<String>> {
    let Some(root) = home::search_dir() else {
        return Ok(Vec::new());
    };
    let manifest =
        Manifest::load(&root.join(format!("v{SCHEMA_VERSION}"))).with_context(|| hint(&root))?;
    let documents = manifest.unwrap_or_default().documents;
    Ok(documents.into_keys().collect())
}

#[derive(Debug, PartialEq, Eq)]
pub struct IndexStatus {
    /// Documents in the index, those only searched with `--dir` included.
    pub documents: usize,
    pub sections: usize,
    /// Size of everything in the search directory.
    pub cache_bytes: u64,
    /// Documents that aren't in the index as they are on disk: changed or
    /// deleted since, or not indexed yet.
    pub stale: usize,
}

/// Describe the index, given the documents a search would cover. Changes
/// nothing.
pub async fn status(paths: Vec<PathBuf>) -> Result<IndexStatus> {
    let root = home::search_dir().context("no home directory (set HOME or VERSO_HOME)")?;
    tokio::task::spawn_blocking(move || status_in(&root, &paths))
        .await
        .context("the search task failed")?
}

fn status_in(root: &Path, paths: &[PathBuf]) -> Result<IndexStatus> {
    let data_dir = root.join(format!("v{SCHEMA_VERSION}"));
    let manifest = Manifest::load(&data_dir)
        .with_context(|| hint(root))?
        .unwrap_or_default();
    // An index that can't be read, or isn't the one the manifest describes,
    // is built again by the next search.
    let indexed = LexicalIndex::open(&lexical_dir(&data_dir))
        .and_then(|index| index.map_or(Ok(None), |index| index.fingerprint()));
    let trusted = matches!(indexed, Ok(Some(f)) if f == manifest.fingerprint());

    let mut covered: BTreeSet<String> = manifest::normalize_paths(paths).into_iter().collect();
    covered.extend(manifest.documents.keys().cloned());
    let is_stale = |path: &&String| {
        manifest::is_gone(Path::new(path))
            || match manifest.check(path, !trusted) {
                Ok(change) => matches!(change, Change::Content { .. }),
                // Whether it changed can't be known, only whether it is missing.
                Err(_) => !trusted || !manifest.is_current(path),
            }
    };
    Ok(IndexStatus {
        documents: manifest.documents.len(),
        sections: manifest.documents.values().map(|d| d.sections.len()).sum(),
        cache_bytes: dir_size(root),
        stale: covered.iter().filter(is_stale).count(),
    })
}

/// Total size of the files under `dir`, leaving out what can't be read, such as
/// files that a running update has just deleted.
fn dir_size(dir: &Path) -> u64 {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let size = |entry: std::fs::DirEntry| match entry.metadata() {
        Ok(meta) if meta.is_dir() => dir_size(&entry.path()),
        Ok(meta) => meta.len(),
        Err(_) => 0,
    };
    entries.map(size).sum()
}

/// Search with the index in `root`. If it has none of the documents yet but
/// another process is updating it, wait up to `wait` for that, and call `on_wait`
/// once if it takes longer than [`SILENT_WAIT`].
fn search_in(
    root: &Path,
    options: &SearchOptions,
    wait: Duration,
    on_wait: &dyn Fn(),
) -> Result<SearchOutcome> {
    create_private_dir(root)?;
    let scope = manifest::normalize_paths(&options.paths);
    let start = Instant::now();
    let deadline = start + wait;
    let silent_until = deadline.min(start + SILENT_WAIT);
    let mut notified = false;
    // Kept from waiting for it until the next attempt has updated the index, or
    // another process could take it in between.
    let mut lock = None;
    loop {
        let outcome = attempt_or_repair(root, options, &scope, &mut lock);
        if let Some(outcome) = outcome.with_context(|| hint(root))? {
            return Ok(outcome);
        }
        if lock.is_some() {
            continue;
        }
        // Finding nothing would look the same as no matches.
        lock = lock_within(root, silent_until).with_context(|| hint(root))?;
        if lock.is_none() && silent_until < deadline {
            if !notified {
                on_wait();
                notified = true;
            }
            lock = lock_within(root, deadline).with_context(|| hint(root))?;
        }
        if lock.is_none() {
            bail!("another process is still building the search index; retry shortly");
        }
    }
}

/// What to do about an index that can't be read or written.
fn hint(root: &Path) -> String {
    format!(
        "can't use the search index; it is only a cache, so you can delete {} and search again",
        root.display()
    )
}

/// [`attempt`], and if the index turns out to be damaged, build it again.
fn attempt_or_repair(
    root: &Path,
    options: &SearchOptions,
    scope: &[String],
    lock: &mut Option<File>,
) -> Result<Option<SearchOutcome>> {
    // Tantivy checks its files' footers but panics on some kinds of damage to
    // the data before them. In a search that happens on this thread; for
    // updates see `LexicalIndex::update_writer`.
    let commit = commit_file(&root.join(format!("v{SCHEMA_VERSION}")));
    let first = catch_unwind(AssertUnwindSafe(|| {
        attempt(root, options, scope, None, lock)
    }));
    match first {
        Ok(Err(e)) if !is_corrupt(&e) => Err(e),
        Ok(Ok(outcome)) => Ok(outcome),
        // The index is only a cache: build it again.
        Ok(Err(_)) | Err(_) => attempt(root, options, scope, Some(&commit), lock),
    }
}

/// What identifies the last commit: the index's list of segments, whose IDs are
/// random. Empty if it can't be read.
fn commit_file(data_dir: &Path) -> Vec<u8> {
    std::fs::read(lexical_dir(data_dir).join("meta.json")).unwrap_or_default()
}

/// Update the index if something changed, and search it. If `damaged` is its
/// [`commit_file`], delete it first. Returns `None` to try again once no other
/// process has the lock: there is nothing to search until then, or the damaged
/// index was replaced already.
///
/// Uses `lock` if it is held already, and releases it after the update.
fn attempt(
    root: &Path,
    options: &SearchOptions,
    scope: &[String],
    damaged: Option<&[u8]>,
    lock: &mut Option<File>,
) -> Result<Option<SearchOutcome>> {
    let data_dir = root.join(format!("v{SCHEMA_VERSION}"));
    let reset = damaged.is_some();
    let rebuild = options.reindex || reset;
    let mut synced = if rebuild {
        None
    } else {
        check_unchanged(&data_dir, scope)?
    };
    if synced.is_none() {
        // Held only for the update; searching a commit needs no lock. With
        // `reset`, don't wait: by then the damaged index may have been replaced.
        let wait = if reset { Duration::ZERO } else { UPDATE_WAIT };
        if lock.is_none() {
            *lock = lock_within(root, Instant::now() + wait)?;
        }
        if lock.is_some() {
            remove_old_versions(root);
            if let Some(damaged) = damaged {
                // `--reindex` replaces it anyway, and would do so again each time.
                if !options.reindex && commit_file(&data_dir) != damaged {
                    return Ok(None);
                }
                remove_index(&data_dir);
            }
            synced = Some(sync(&data_dir, scope, rebuild)?);
        }
    }
    *lock = None;
    let (snapshot, freshness, unreadable) = match synced {
        Some((snapshot, unreadable)) => (snapshot, Freshness::Synced, unreadable),
        None if scope.is_empty() => {
            // Nothing to wait for.
            return Ok(Some(SearchOutcome {
                results: Vec::new(),
                freshness: Freshness::Snapshot,
                unreadable: Vec::new(),
            }));
        }
        // The index is damaged, and only the lock's holder can replace it.
        None if reset => return Ok(None),
        None => match last_commit(&data_dir, scope)? {
            Some(snapshot) => {
                let unreadable = scope.iter().filter(|p| !manifest::is_readable(p));
                (snapshot, Freshness::Snapshot, unreadable.cloned().collect())
            }
            None => return Ok(None),
        },
    };
    let results = match &options.query {
        Some(query) => snapshot.search(query, scope, options.limit, options.fuzzy.min(2))?,
        None => Vec::new(),
    };
    Ok(Some(SearchOutcome {
        results,
        freshness,
        unreadable,
    }))
}

/// The index and the documents in scope that couldn't be read.
type Synced = (Snapshot, Vec<String>);

/// Without the lock, check whether [`sync`] would have nothing to do. If so,
/// returns the same as it would.
fn check_unchanged(data_dir: &Path, scope: &[String]) -> Result<Option<Synced>> {
    let Some(manifest) = Manifest::load(data_dir)? else {
        return Ok(None);
    };
    let Some(index) = LexicalIndex::open(&lexical_dir(data_dir))? else {
        return Ok(None);
    };
    // The index is also another one while a process is between saving the two.
    let Some(snapshot) = index.snapshot_of(&manifest.fingerprint())? else {
        return Ok(None);
    };
    if manifest.has_gone() {
        return Ok(None);
    }
    let mut unreadable = Vec::new();
    for path in scope {
        match manifest.check(path, false) {
            Ok(Change::None) => {}
            Ok(_) => return Ok(None),
            Err(_) => unreadable.push(path.clone()),
        }
    }
    Ok(Some((snapshot, unreadable)))
}

/// The last commit, for searching it while another process updates the index.
/// `None` if there is none yet, or none with any of the documents in `scope`.
fn last_commit(data_dir: &Path, scope: &[String]) -> Result<Option<Snapshot>> {
    let Some(index) = LexicalIndex::open(&lexical_dir(data_dir))? else {
        return Ok(None);
    };
    let snapshot = index.snapshot()?;
    // The manifest can list documents without records: those that couldn't be
    // read when a damaged index was built again.
    Ok(snapshot.has_any(scope)?.then_some(snapshot))
}

/// Bring the index up to date with the documents in `scope`, and drop those
/// that are gone from disk. With `reindex`, index these and all documents
/// indexed before again. Returns the ones that couldn't be read, with the index as
/// it is then: later, another process may delete it. Call with the lock held.
fn sync(data_dir: &Path, scope: &[String], reindex: bool) -> Result<Synced> {
    let lexical_dir = lexical_dir(data_dir);
    std::fs::create_dir_all(&lexical_dir)
        .with_context(|| format!("failed to create {}", lexical_dir.display()))?;
    let index = match LexicalIndex::open(&lexical_dir)? {
        Some(index) => index,
        None => LexicalIndex::create(&lexical_dir)?,
    };
    // After a crash the manifest may describe an earlier commit, or an index
    // that is gone. Trusting it would hide documents from every later search,
    // but it still lists documents to index.
    let mut manifest = Manifest::load(data_dir)?.unwrap_or_default();
    let rebuild = reindex || index.fingerprint()? != Some(manifest.fingerprint());
    let gone = manifest.prune();

    let mut paths: BTreeSet<String> = scope.iter().cloned().collect();
    let mut writer = None;
    if rebuild {
        // Until the commit, searches still see the old records. Those of a
        // document that can't be read now are all there is of it, so they stay.
        paths.extend(manifest.documents.keys().cloned());
        let keep = manifest.unreadable();
        if keep.is_empty() {
            writer.insert(index.writer()?).remove_all()?;
        } else {
            let writer = writer.insert(index.update_writer()?);
            writer.remove_all_except(&keep)?;
        }
    } else if !gone.is_empty() {
        let writer = writer.insert(index.update_writer()?);
        gone.iter().for_each(|path| writer.remove(path));
    }

    let mut unreadable = Vec::new();
    let mut touched = false;
    for path in paths {
        match manifest.check(&path, rebuild) {
            Ok(Change::None) => {}
            Ok(Change::Touched(stat)) => {
                if let Some(entry) = manifest.documents.get_mut(&path) {
                    entry.stat = stat;
                    touched = true;
                }
            }
            Ok(Change::Content {
                stat,
                content_hash,
                content,
            }) => {
                let doc = chunker::chunk(&content, &file_stem(&path));
                let writer = match &writer {
                    Some(writer) => writer,
                    None => writer.insert(index.update_writer()?),
                };
                writer.put(&path, &doc)?;
                let sections = doc.sections.into_iter().map(|s| s.hash).collect();
                let entry = DocEntry {
                    stat,
                    content_hash,
                    sections,
                };
                manifest.documents.insert(path, entry);
            }
            Err(_) => {
                if rebuild {
                    // Any records it has are from before the rebuild.
                    manifest.mark_stale(&path);
                }
                unreadable.push(path);
            }
        }
    }

    // The index first: see `Manifest::save`.
    let changed = writer.is_some();
    if let Some(writer) = writer {
        writer.commit(&manifest.fingerprint())?;
    }
    if changed || touched {
        manifest.save(data_dir)?;
    }
    Ok((index.snapshot()?, unreadable))
}

fn lexical_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("lexical")
}

/// A document's file name without the extension.
fn file_stem(path: &str) -> String {
    let stem = Path::new(path).file_stem().unwrap_or_default();
    stem.to_string_lossy().into_owned()
}

/// The part of a document's path that says something about it. Every document
/// ends in `.md` and most are in the home directory, so a search for "user"
/// would find them all on a system that keeps those in `/Users`.
fn searchable_path(path: &str) -> String {
    let path = Path::new(path).with_extension("");
    let home = home::user_home_dir().map(|h| std::fs::canonicalize(&h).unwrap_or(h));
    let below_home = home.and_then(|h| path.strip_prefix(h).ok());
    below_home.unwrap_or(&path).to_string_lossy().into_owned()
}

fn is_corrupt(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<TantivyError>()
        .is_some_and(lexical::is_corrupt)
}

/// Take the lock for updating the index, or return `None` when another
/// process has it. The lock lasts as long as the returned file stays open.
fn try_lock(root: &Path) -> Result<Option<File>> {
    // Outside the versioned directories because it must never be deleted:
    // two processes could then each lock a file of that name.
    let path = root.join("search.lock");
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("failed to lock {}", path.display()))
        }
    }
}

/// Like [`try_lock`], but try again until `deadline`.
fn lock_within(root: &Path, deadline: Instant) -> Result<Option<File>> {
    loop {
        let lock = try_lock(root)?;
        if lock.is_some() || Instant::now() >= deadline {
            return Ok(lock);
        }
        std::thread::sleep(LOCK_POLL_INTERVAL);
    }
}

/// Create the search directory for this user only: it holds the text of all
/// indexed documents, including ones in directories others can't read.
fn create_private_dir(dir: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    if let Some(parent) = dir.parent() {
        // With ordinary permissions, like everything else that creates it.
        builder
            .create(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .with_context(|| format!("failed to create {}", dir.display()))?;
    // The mode above only applies to a directory that didn't exist.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let restrict = || -> std::io::Result<()> {
            if std::fs::metadata(dir)?.permissions().mode() & 0o077 != 0 {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        };
        restrict()
            .with_context(|| format!("failed to restrict permissions of {}", dir.display()))?;
    }
    Ok(())
}

/// Delete the data of earlier schema versions. Anything still in use (open
/// files can't be deleted on Windows) is left for a later search.
fn remove_old_versions(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let version = name
            .to_str()
            .and_then(|n| n.strip_prefix('v')?.parse().ok());
        if version.is_some_and(|v: u32| v < SCHEMA_VERSION) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Delete a damaged index, but not the manifest, which lists the documents to
/// index again. The index's file lists go first: without them, files that can't
/// be deleted yet do no harm to the index that replaces it.
fn remove_index(data_dir: &Path) {
    let lexical_dir = lexical_dir(data_dir);
    for file in ["meta.json", ".managed.json"] {
        let _ = std::fs::remove_file(lexical_dir.join(file));
    }
    let _ = std::fs::remove_dir_all(lexical_dir);
}

#[cfg(test)]
mod tests;
