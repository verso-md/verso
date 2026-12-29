//! Whether the daemon may sync with a remote by itself: the `remotes`
//! table of `state.db`. What the user decides is about a document on a server
//! (its URL and `doc_id`), not a path, so it holds for every copy of the
//! document on this machine.
//!
//! - A remote that was never used from this machine, such as one that came
//!   with a `git clone` or a bundle, isn't even contacted.
//! - Nothing is uploaded before the user allowed that: by sharing the document,
//!   with `verso daemon allow`, or by answering `verso daemon start`.
//!   Nothing else counts: not `verso push`, nor being up to date.
//! - A document that its server says was deleted isn't synced any more, whatever
//!   the user decided (protocol §3.6).

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Transaction};
use std::collections::HashMap;
use std::path::Path;
use verso_core::store::Store;

use crate::{home, index, state};

/// What the user has decided about a remote. The default is for one that
/// nothing is known about.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Consent {
    /// The remote was set up or used by a command on this machine.
    pub(crate) is_set_up: bool,
    /// Whether to upload to it. `None` if that waits for the user.
    pub(crate) upload: Option<bool>,
    /// The server said that the document was deleted from it.
    pub(crate) is_deleted: bool,
}

impl Consent {
    pub(crate) fn may_upload(self) -> bool {
        self.upload == Some(true) && !self.is_deleted
    }

    /// Whether to talk to the server at all.
    pub(crate) fn may_contact(self) -> bool {
        (self.is_set_up || self.may_upload()) && !self.is_deleted
    }
}

/// All that is known, for the daemon.
#[derive(Debug, Default)]
pub(crate) struct Consents {
    remotes: HashMap<(String, String), Consent>,
}

impl Consents {
    pub(crate) fn read(conn: &Connection) -> Result<Self> {
        let mut query =
            conn.prepare("SELECT url, doc_id, is_set_up, may_upload, is_deleted FROM remotes")?;
        let rows = query.query_map([], |row| {
            let consent = Consent {
                is_set_up: row.get(2)?,
                upload: row.get(3)?,
                is_deleted: row.get(4)?,
            };
            Ok(((row.get(0)?, row.get(1)?), consent))
        })?;
        let remotes = rows.collect::<rusqlite::Result<_>>()?;
        Ok(Consents { remotes })
    }

    /// The user agreed to all of `remotes`, each a URL and `doc_id`.
    #[cfg(test)]
    pub(crate) fn allowing(remotes: &[(&str, &str)]) -> Self {
        let consent = Consent {
            is_set_up: true,
            upload: Some(true),
            is_deleted: false,
        };
        let key = |(url, id): &(&str, &str)| (key_url(url).to_string(), id.to_string());
        Consents {
            remotes: remotes.iter().map(|r| (key(r), consent)).collect(),
        }
    }

    /// What the daemon may do with the document `doc_id` on the server `url`.
    pub(crate) fn get(&self, url: &str, doc_id: &str) -> Consent {
        let key = (key_url(url).to_string(), doc_id.to_string());
        self.remotes.get(&key).copied().unwrap_or_default()
    }
}

/// A server's URL as the table has it.
fn key_url(url: &str) -> &str {
    url.trim_end_matches('/')
}

/// What the database says now about the document `doc_id` on the server `url`.
pub(crate) fn of(url: &str, doc_id: &str) -> Result<Consent> {
    let Some(dir) = home::verso_home_dir().filter(|dir| state::exists(dir)) else {
        return Ok(Consent::default());
    };
    let conn = state::open_to_read(&dir)?;
    let sql =
        "SELECT is_set_up, may_upload, is_deleted FROM remotes WHERE url = ?1 AND doc_id = ?2";
    let consent = conn.query_row(sql, (key_url(url), doc_id), |row| {
        Ok(Consent {
            is_set_up: row.get(0)?,
            upload: row.get(1)?,
            is_deleted: row.get(2)?,
        })
    });
    Ok(consent.optional()?.unwrap_or_default())
}

/// Record that a command on this machine used this remote, and that it worked.
/// That decides nothing about uploading. A document that was said to be deleted
/// is there after all, so it is synced again.
pub(crate) fn note_used(tx: &Transaction, url: &str, doc_id: &str) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO remotes (url, doc_id, is_set_up) VALUES (?1, ?2, 1)
         ON CONFLICT (url, doc_id) DO UPDATE SET is_set_up = 1, is_deleted = 0",
        (key_url(url), doc_id),
    )?;
    Ok(())
}

/// Record that a command on this machine set up this remote, without contacting
/// it. So a deleted document stays that.
pub(crate) fn set_up(url: &str, doc_id: &str) -> Result<()> {
    index::write_home(|tx| {
        tx.execute(
            "INSERT INTO remotes (url, doc_id, is_set_up) VALUES (?1, ?2, 1)
             ON CONFLICT (url, doc_id) DO UPDATE SET is_set_up = 1",
            (key_url(url), doc_id),
        )?;
        Ok(())
    })
}

/// Record that the server says the document was deleted from it.
pub(crate) fn note_deleted(url: &str, doc_id: &str) -> Result<()> {
    index::write_home(|tx| {
        tx.execute(
            "INSERT INTO remotes (url, doc_id, is_deleted) VALUES (?1, ?2, 1)
             ON CONFLICT (url, doc_id) DO UPDATE SET is_deleted = 1",
            (key_url(url), doc_id),
        )?;
        Ok(())
    })
}

/// Record the user's decision about these remotes, each a URL and `doc_id`.
pub(crate) fn decide(remotes: &[(&str, &str)], may_upload: bool) -> Result<()> {
    index::write_home(|tx| {
        for (url, doc_id) in remotes {
            tx.execute(
                "INSERT INTO remotes (url, doc_id, may_upload) VALUES (?1, ?2, ?3)
                 ON CONFLICT (url, doc_id) DO UPDATE SET may_upload = excluded.may_upload,
                     is_deleted = is_deleted AND NOT excluded.may_upload",
                (key_url(url), doc_id, may_upload),
            )?;
        }
        Ok(())
    })
}

/// Record that the user shared a document, so uploads are wanted, unless they
/// decided against ones by the daemon.
pub(crate) fn note_shared(url: &str, doc_id: &str) -> Result<()> {
    index::write_home(|tx| {
        note_used(tx, url, doc_id)?;
        tx.execute(
            "UPDATE remotes SET may_upload = 1
             WHERE url = ?1 AND doc_id = ?2 AND may_upload IS NULL",
            (key_url(url), doc_id),
        )?;
        Ok(())
    })
}

/// As if this machine had never seen the remote.
#[cfg(test)]
pub(crate) fn forget(url: &str, doc_id: &str) {
    index::write_home(|tx| {
        let sql = "DELETE FROM remotes WHERE url = ?1 AND doc_id = ?2";
        Ok(tx.execute(sql, (key_url(url), doc_id))?)
    })
    .unwrap();
}

/// Every document in the index that waits for a decision, with its remote,
/// except missing, excluded and archived ones. Works without the daemon.
pub(crate) fn undecided() -> Result<Vec<(String, crate::sync::SyncTarget)>> {
    let Some(dir) = home::verso_home_dir().filter(|dir| state::exists(dir)) else {
        return Ok(Vec::new());
    };
    let consents = Consents::read(&state::open_to_read(&dir)?)?;
    let mut found = Vec::new();
    let is_there = |e: &index::IndexEntry| Path::new(&e.path).exists();
    for entry in index::read_unarchived()?.into_iter().filter(is_there) {
        let Ok(store) = Store::open_for_file(Path::new(&entry.path)) else {
            continue;
        };
        // Without waiting for the store's lock, which would hold up all others.
        let Some(config) = crate::catalog::read_config_now(&store) else {
            continue;
        };
        if config.sync.excluded.unwrap_or(entry.excluded) {
            continue;
        }
        let Some(target) = crate::sync::SyncTarget::of(&config) else {
            continue;
        };
        let consent = consents.get(&target.url, &target.doc_id);
        if consent.upload.is_none()
            && !consent.is_deleted
            && (target.auto_push || !consent.is_set_up)
        {
            found.push((entry.path, target));
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_only_the_user_decides_about_uploads() {
        const URL: &str = "https://consent.example";
        let at = |doc: &str| of("https://consent.example/", doc).unwrap();
        assert_eq!(at("a"), Consent::default());
        assert!(!at("a").may_contact(), "never used from here");

        set_up(URL, "a").unwrap();
        assert!(at("a").may_contact() && at("a").upload.is_none());
        assert_eq!(at("b"), Consent::default(), "another remote");

        decide(&[("https://consent.example/", "a")], false).unwrap();
        set_up(URL, "a").unwrap();
        note_shared(URL, "a").unwrap();
        assert_eq!(at("a").upload, Some(false), "kept as the user wants it");
        decide(&[(URL, "a")], true).unwrap();
        assert!(at("a").may_upload());
        note_shared(URL, "d").unwrap();
        assert!(at("d").may_upload() && at("d").is_set_up);

        // Until the user asks for it again.
        note_deleted(URL, "d").unwrap();
        assert!(at("d").is_deleted && !at("d").may_contact() && !at("d").may_upload());
        decide(&[(URL, "d")], false).unwrap();
        assert!(at("d").is_deleted);
        decide(&[(URL, "d")], true).unwrap();
        assert!(at("d").may_upload());
        note_deleted(URL, "d").unwrap();
        // `verso remote add` doesn't ask the server.
        set_up(URL, "d").unwrap();
        assert!(at("d").is_deleted && !at("d").may_contact());
        note_shared(URL, "d").unwrap();
        assert!(at("d").may_contact());
        note_deleted(URL, "d").unwrap();

        let conn = state::open(&home::verso_home_dir().unwrap()).unwrap();
        let all = Consents::read(&conn).unwrap();
        for doc in ["a", "b", "d"] {
            assert_eq!(all.get(URL, doc), at(doc));
        }
    }
}
