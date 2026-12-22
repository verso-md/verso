//! One file watcher for many documents. Each directory is watched once,
//! however many documents in it, or browser tabs, need it.

use notify::event::{AccessKind, AccessMode, EventKind};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

/// Watches directories, but not what is in their subdirectories, and sends
/// every event to every subscriber.
#[derive(Default)]
pub(crate) struct DirWatcher {
    /// Never locked by the watcher's own thread: changing what is watched can
    /// wait for that thread.
    watched: Mutex<Watched>,
    subscribers: Arc<Mutex<Vec<UnboundedSender<Event>>>>,
}

#[derive(Default)]
struct Watched {
    /// Started with the first directory.
    watcher: Option<RecommendedWatcher>,
    dirs: HashMap<PathBuf, WatchedDir>,
}

struct WatchedDir {
    /// How many [`DirWatch`]es there are of it.
    users: usize,
    /// The directory that was there when the watch began.
    id: Option<DirId>,
}

/// Keeps a directory watched until it is dropped.
pub(crate) struct DirWatch {
    watcher: Arc<DirWatcher>,
    /// With symlinks resolved, which is also how events name it.
    dir: PathBuf,
    /// The path it was asked for by, whose symlinks may come to lead elsewhere.
    asked: PathBuf,
    id: Option<DirId>,
}

impl DirWatcher {
    /// Every event from now on. A rescan event ([`Event::need_rescan`]) means
    /// others may have been lost.
    pub(crate) fn subscribe(&self) -> UnboundedReceiver<Event> {
        // Unbounded, so the watcher's thread never waits for a subscriber,
        // which may be waiting for it.
        let (tx, rx) = unbounded_channel();
        self.subscribers.lock().unwrap().push(tx);
        rx
    }

    /// Watch `dir`. When another directory has taken the place of one that
    /// was watched, the new one is watched from here on.
    pub(crate) fn watch(self: &Arc<Self>, dir: &Path) -> notify::Result<DirWatch> {
        let id = DirId::of(dir);
        let asked = dir.to_path_buf();
        let dir = dir.canonicalize()?;
        let mut watched = self.watched.lock().unwrap();
        let Watched { watcher, dirs } = &mut *watched;
        let is_watched = dirs.get(&dir).is_some_and(|d| d.id == id);
        if !is_watched {
            let watcher = match watcher {
                Some(watcher) => watcher,
                None => watcher.insert(self.start()?),
            };
            if dirs.contains_key(&dir) {
                // Fails if the watch went away with the old directory.
                let _ = watcher.unwatch(&dir);
            }
            let result = watcher.watch(&dir, RecursiveMode::NonRecursive);
            self.note_restart();
            result?;
        }
        let entry = dirs.entry(dir.clone()).or_insert(WatchedDir {
            users: 0,
            id: id.clone(),
        });
        entry.users += 1;
        entry.id.clone_from(&id);
        drop(watched);
        Ok(DirWatch {
            watcher: self.clone(),
            dir,
            asked,
            id,
        })
    }

    fn start(&self) -> notify::Result<RecommendedWatcher> {
        let subscribers = self.subscribers.clone();
        notify::recommended_watcher(move |event: notify::Result<Event>| {
            // An error can mean lost events.
            let event = event.unwrap_or_else(|_| rescan());
            // inotify also reports opens and reads. A subscriber's own reads
            // would look like changes to it, and never end.
            let is_read = matches!(event.kind, EventKind::Access(k) if k != AccessKind::Close(AccessMode::Write));
            if !is_read {
                send(&subscribers, &event);
            }
        })
    }

    /// FSEvents has to stop and start again to change what it watches, and
    /// doesn't report what happens in between.
    fn note_restart(&self) {
        if cfg!(target_os = "macos") {
            send(&self.subscribers, &rescan());
        }
    }

    fn release(&self, dir: &Path) {
        let mut watched = self.watched.lock().unwrap();
        let Watched { watcher, dirs } = &mut *watched;
        let Some(entry) = dirs.get_mut(dir) else {
            return;
        };
        entry.users -= 1;
        if entry.users > 0 {
            return;
        }
        dirs.remove(dir);
        if dirs.is_empty() {
            *watcher = None;
        } else if let Some(watcher) = watcher {
            let _ = watcher.unwatch(dir);
            self.note_restart();
        }
    }
}

fn rescan() -> Event {
    Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)
}

fn send(subscribers: &Mutex<Vec<UnboundedSender<Event>>>, event: &Event) {
    let mut subscribers = subscribers.lock().unwrap();
    subscribers.retain(|tx| tx.send(event.clone()).is_ok());
}

impl DirWatch {
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether the path still leads to the directory that is watched, not to
    /// another put in its place, as `unpack --force` does.
    pub(crate) fn is_current(&self) -> bool {
        let id = DirId::of(&self.asked);
        id.is_some() && id == self.id
    }
}

impl Drop for DirWatch {
    fn drop(&mut self) {
        self.watcher.release(&self.dir);
    }
}

/// Whether a change to the file `name` in a store directory can be ignored:
/// the advisory `lock`, and the temporary files of atomic writes.
pub(crate) fn is_store_noise(name: &str) -> bool {
    name == "lock" || name.contains(".verso-tmp-")
}

/// Tells a directory from another one put in its place.
#[derive(Clone, PartialEq)]
struct DirId {
    #[cfg(unix)]
    inode: (u64, u64),
    /// Also on Unix, where a new directory can get the old one's inode.
    created: Option<std::time::SystemTime>,
}

impl DirId {
    fn of(dir: &Path) -> Option<Self> {
        let meta = std::fs::metadata(dir).ok()?;
        Some(DirId {
            #[cfg(unix)]
            inode: {
                use std::os::unix::fs::MetadataExt;
                (meta.dev(), meta.ino())
            },
            created: meta.created().ok(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Write `file` until an event names it, or time is up.
    async fn is_reported(events: &mut UnboundedReceiver<Event>, file: &Path) -> bool {
        let name = file.file_name();
        for i in 0..20 {
            std::fs::write(file, i.to_string()).unwrap();
            let wait = async {
                while let Some(event) = events.recv().await {
                    if event.paths.iter().any(|p| p.file_name() == name) {
                        return;
                    }
                }
            };
            if tokio::time::timeout(Duration::from_millis(250), wait)
                .await
                .is_ok()
            {
                return true;
            }
        }
        false
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_a_directory_is_watched_once_until_its_last_user_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let watcher = Arc::new(DirWatcher::default());
        let mut events = watcher.subscribe();
        let first = watcher.watch(&a).unwrap();
        let second = watcher.watch(&tmp.path().join("b/../a")).unwrap();
        let other = watcher.watch(&b).unwrap();
        assert_eq!(watcher.watched.lock().unwrap().dirs.len(), 2);
        drop(first);
        assert!(is_reported(&mut events, &a.join("x")).await);
        assert!(is_reported(&mut events, &b.join("y")).await);
        drop(second);
        assert_eq!(watcher.watched.lock().unwrap().dirs.len(), 1);
        assert!(is_reported(&mut events, &b.join("z")).await);
        drop(other);
        assert!(watcher.watched.lock().unwrap().watcher.is_none());
        assert!(watcher.watch(&tmp.path().join("missing")).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_a_replaced_directory_is_watched_again_for_all_users() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("a");
        std::fs::create_dir(&dir).unwrap();
        let watcher = Arc::new(DirWatcher::default());
        let mut events = watcher.subscribe();
        let old = watcher.watch(&dir).unwrap();
        assert!(old.is_current());
        std::fs::remove_dir(&dir).unwrap();
        assert!(!old.is_current());
        std::fs::create_dir(&dir).unwrap();
        assert!(!old.is_current());
        let new = watcher.watch(&dir).unwrap();
        assert!(new.is_current());
        drop(old);
        assert!(is_reported(&mut events, &dir.join("x")).await);
    }

    #[cfg(unix)]
    #[test]
    fn test_a_symlink_that_leads_elsewhere_makes_a_watch_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        let link = tmp.path().join("link");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        std::os::unix::fs::symlink(&a, &link).unwrap();
        let watcher = Arc::new(DirWatcher::default());
        let old = watcher.watch(&link).unwrap();
        assert!(old.is_current());
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&b, &link).unwrap();
        assert!(!old.is_current());
        let new = watcher.watch(&link).unwrap();
        assert!(new.is_current());
        assert_eq!(new.dir(), b.canonicalize().unwrap());
    }
}
