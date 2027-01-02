//! What the search index holds of each document, for telling which documents
//! changed since the last search without reading them all.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{Error, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::index;

const FILE_NAME: &str = "manifest.json";

/// A file's modification time and length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStat {
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    pub byte_len: u64,
}

impl FileStat {
    /// Fails for anything but a regular file: opening a named pipe, for one,
    /// could wait forever.
    pub fn read(path: &Path) -> std::io::Result<Self> {
        let meta = std::fs::metadata(path)?;
        if !meta.is_file() {
            return Err(Error::new(ErrorKind::InvalidInput, "not a regular file"));
        }
        let (mtime_secs, mtime_nanos) = match meta.modified()?.duration_since(UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
            Err(e) => {
                let d = e.duration();
                (-(d.as_secs() as i64), d.subsec_nanos())
            }
        };
        Ok(Self {
            mtime_secs,
            mtime_nanos,
            byte_len: meta.len(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocEntry {
    #[serde(flatten)]
    pub stat: FileStat,
    /// SHA-256 of the file's bytes.
    pub content_hash: String,
    /// The hash of each section, in document order.
    pub sections: Vec<String>,
}

/// How a file compares with what the manifest says of it.
#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    /// Same modification time and length. The file can be opened, but wasn't
    /// read.
    None,
    /// Same content under a new modification time.
    Touched(FileStat),
    /// New to the manifest, or its content changed.
    Content {
        stat: FileStat,
        content_hash: String,
        content: String,
    },
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// Keyed by normalized path (see [`normalize_paths`]).
    pub documents: BTreeMap<String, DocEntry>,
}

impl Manifest {
    /// The manifest in `dir`, or `None` if there is none that can be read, in
    /// which case nothing is known about what the index holds.
    pub fn load(dir: &Path) -> Result<Option<Self>> {
        let path = dir.join(FILE_NAME);
        match std::fs::read(&path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("failed to read {}", path.display())),
        }
    }

    /// Identifies the indexed content. The index stores this with each commit,
    /// so that a manifest can be told apart from one that describes another
    /// commit.
    pub fn fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        for (path, entry) in &self.documents {
            for part in [path, &entry.content_hash] {
                hasher.update((part.len() as u64).to_le_bytes());
                hasher.update(part.as_bytes());
            }
        }
        hex::encode(hasher.finalize())
    }

    /// Atomically replace the manifest in `dir`. Call this only after
    /// committing the index: a crash in between leaves the old manifest,
    /// whose fingerprint doesn't match the commit's.
    pub fn save(&self, dir: &Path) -> Result<()> {
        let path = dir.join(FILE_NAME);
        let write = || -> Result<()> {
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            tmp.write_all(&serde_json::to_vec(self)?)?;
            tmp.persist(&path)?;
            Ok(())
        };
        write().with_context(|| format!("failed to write {}", path.display()))
    }

    /// Compare a file with its entry. With `force` its content always counts
    /// as changed.
    pub fn check(&self, path: &str, force: bool) -> std::io::Result<Change> {
        let file = Path::new(path);
        verso_core::store::check_working_copy_link(file).map_err(Error::other)?;
        // Before reading: if the file changes in between, the stat is out of
        // date and the next check reads the file again.
        let stat = FileStat::read(file)?;
        // Even if it is unchanged, to notice one that can't be read anymore.
        let mut opened = File::open(file)?;
        let entry = self.documents.get(path).filter(|_| !force);
        if entry.is_some_and(|e| e.stat == stat) {
            return Ok(Change::None);
        }
        let mut bytes = Vec::new();
        opened.read_to_end(&mut bytes)?;
        let content_hash = hex::encode(Sha256::digest(&bytes));
        if entry.is_some_and(|e| e.content_hash == content_hash) {
            return Ok(Change::Touched(stat));
        }
        Ok(Change::Content {
            stat,
            content_hash,
            content: String::from_utf8_lossy(&bytes).into_owned(),
        })
    }

    /// Whether [`Manifest::prune`] would remove something.
    pub fn has_gone(&self) -> bool {
        self.documents.keys().any(|path| is_gone(Path::new(path)))
    }

    /// Remove and return the documents that are no longer on disk. Being
    /// outside the current search's scope is no reason to remove one.
    pub fn prune(&mut self) -> Vec<String> {
        let gone: Vec<String> = self
            .documents
            .keys()
            .filter(|path| is_gone(Path::new(path)))
            .cloned()
            .collect();
        for path in &gone {
            self.documents.remove(path);
        }
        gone
    }

    /// The documents that can't be read at the moment.
    pub fn unreadable(&self) -> Vec<String> {
        let paths = self.documents.keys();
        paths.filter(|path| !is_readable(path)).cloned().collect()
    }

    /// Make the document's next [`Manifest::check`] find a change, whatever
    /// the file holds by then.
    pub fn mark_stale(&mut self, path: &str) {
        if let Some(entry) = self.documents.get_mut(path) {
            entry.content_hash.clear();
            entry.stat.byte_len = u64::MAX;
        }
    }

    /// Whether there is an entry that isn't marked stale.
    pub fn is_current(&self, path: &str) -> bool {
        let entry = self.documents.get(path);
        entry.is_some_and(|entry| !entry.content_hash.is_empty())
    }
}

/// The text of the document at `path`, as [`Manifest::check`] reads it.
pub fn read_text(path: &Path) -> std::io::Result<String> {
    verso_core::store::check_working_copy_link(path).map_err(Error::other)?;
    FileStat::read(path)?;
    let bytes = std::fs::read(path)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Whether the document can be read at the moment.
pub fn is_readable(path: &str) -> bool {
    let read = || {
        FileStat::read(Path::new(path))?;
        File::open(path)?.read(&mut [0])
    };
    read().is_ok()
}

/// Whether there is certainly no such file. An error such as a parent
/// directory that can't be accessed doesn't say so.
pub fn is_gone(path: &Path) -> bool {
    match path.try_exists() {
        Ok(exists) => !exists,
        // A parent is a file now.
        Err(e) => e.kind() == ErrorKind::NotADirectory,
    }
}

/// The documents' paths as the index and manifest spell them, each once,
/// without the ones that don't exist.
pub fn normalize_paths(paths: &[PathBuf]) -> Vec<String> {
    let mut seen = HashSet::new();
    paths
        .iter()
        .filter_map(|path| index::canonicalize_index_path(path).ok())
        .filter(|path| !is_gone(Path::new(path)) && seen.insert(path.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, SystemTime};

    fn set_mtime(path: &Path, time: SystemTime) {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(time).unwrap();
    }

    /// A manifest that is up to date with `path`.
    fn manifest_of(path: &Path) -> (Manifest, String) {
        let key = path.to_str().unwrap().to_string();
        let mut manifest = Manifest::default();
        let Change::Content {
            stat, content_hash, ..
        } = manifest.check(&key, false).unwrap()
        else {
            panic!("a new document counts as changed");
        };
        manifest.documents.insert(
            key.clone(),
            DocEntry {
                stat,
                content_hash,
                sections: vec!["s".into()],
            },
        );
        (manifest, key)
    }

    #[test]
    fn same_mtime_and_length_skips_reading() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.md");
        fs::write(&file, "one").unwrap();
        let mtime = SystemTime::now() - Duration::from_secs(100);
        set_mtime(&file, mtime);
        let (manifest, key) = manifest_of(&file);
        assert_eq!(manifest.check(&key, false).unwrap(), Change::None);

        // Different content behind the same stat shows the file isn't read.
        fs::write(&file, "two").unwrap();
        set_mtime(&file, mtime);
        assert_eq!(manifest.check(&key, false).unwrap(), Change::None);
        assert!(matches!(
            manifest.check(&key, true).unwrap(),
            Change::Content { .. }
        ));
    }

    #[test]
    fn new_mtime_with_the_same_content_is_only_touched() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.md");
        fs::write(&file, "one").unwrap();
        let (manifest, key) = manifest_of(&file);

        set_mtime(&file, SystemTime::now() + Duration::from_secs(100));
        let stat = FileStat::read(&file).unwrap();
        assert_eq!(manifest.check(&key, false).unwrap(), Change::Touched(stat));

        fs::write(&file, "other").unwrap();
        let Change::Content { content, .. } = manifest.check(&key, false).unwrap() else {
            panic!("the content changed");
        };
        assert_eq!(content, "other");
    }

    #[test]
    fn times_before_the_epoch_and_invalid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.md");
        fs::write(&file, b"ok \xff").unwrap();
        set_mtime(&file, UNIX_EPOCH - Duration::from_secs(5));
        assert_eq!(FileStat::read(&file).unwrap().mtime_secs, -5);
        let (manifest, key) = manifest_of(&file);
        assert_eq!(manifest.check(&key, false).unwrap(), Change::None);
    }

    #[test]
    fn prune_removes_only_what_left_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let (kept, gone) = (dir.path().join("kept.md"), dir.path().join("gone.md"));
        fs::write(&kept, "k").unwrap();
        fs::write(&gone, "g").unwrap();
        let (mut manifest, kept_key) = manifest_of(&kept);
        let (other, gone_key) = manifest_of(&gone);
        manifest.documents.extend(other.documents);

        assert!(manifest.prune().is_empty());
        fs::remove_file(&gone).unwrap();
        assert_eq!(manifest.prune(), [gone_key]);
        assert_eq!(manifest.documents.keys().collect::<Vec<_>>(), [&kept_key]);
    }

    #[test]
    fn save_replaces_the_file_and_leaves_no_temporary_one() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Manifest::load(dir.path()).unwrap(), None);
        let file = dir.path().join("a.md");
        fs::write(&file, "one").unwrap();
        let (manifest, _) = manifest_of(&file);
        Manifest::default().save(dir.path()).unwrap();
        manifest.save(dir.path()).unwrap();
        assert_eq!(Manifest::load(dir.path()).unwrap(), Some(manifest));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);

        fs::write(dir.path().join(FILE_NAME), "{\"docu").unwrap();
        assert_eq!(Manifest::load(dir.path()).unwrap(), None);
    }

    #[test]
    fn paths_are_normalized_and_deduplicated() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("a.md"), "a").unwrap();
        let paths = [
            root.join("a.md"),
            root.join("sub/../a.md"),
            root.join("missing.md"),
        ];
        assert_eq!(
            normalize_paths(&paths),
            [root.join("a.md").to_str().unwrap()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_directories_resolve_but_symlinked_documents_keep_their_name() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir(root.join("real")).unwrap();
        fs::write(root.join("real/source.md"), "a").unwrap();
        symlink(root.join("real"), root.join("alias")).unwrap();
        symlink("source.md", root.join("real/demo.md")).unwrap();
        let paths = [
            root.join("alias/demo.md"),
            root.join("real/demo.md"),
            root.join("alias/source.md"),
        ];
        assert_eq!(
            normalize_paths(&paths),
            [
                root.join("real/demo.md").to_str().unwrap(),
                root.join("real/source.md").to_str().unwrap()
            ]
        );
    }
}
