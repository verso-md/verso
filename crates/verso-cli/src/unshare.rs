//! `verso unshare`: deletes a document from its server with the owner key
//! ([`crate::owner_keys`]). What is on this machine stays, except the remote in
//! the document's config, so that the document can be shared anew.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use verso_core::store::Store;

use crate::cli::{self, DocumentDeleted, OwnerKeyRefused};
use crate::owner_keys::{self, OwnerKey};
use crate::serve::redact_url_userinfo;
use crate::terminal::printable;
use crate::{index, remote_api};

const COPIES_REMAIN: &str = "Copies that other people have pulled remain";

/// The document to delete.
struct Shared {
    url: String,
    doc_id: String,
    /// The local copy, and its path as the user knows it, if there is one.
    copy: Option<(Store, PathBuf)>,
}

impl Shared {
    /// From the command's `target`, a file or a share URL.
    fn find(target: &str, remote: Option<&str>) -> Result<Self> {
        if cli::is_verso_url(target) {
            if remote.is_some() {
                bail!("cannot specify both a URL and a remote name");
            }
            let (url, doc_id, _) = cli::parse_verso_url(target)?;
            // Not needed to delete the document.
            let entry = index::find_local_copy(&url, &doc_id, &mut Vec::new());
            let path = entry.ok().flatten().map(|e| PathBuf::from(e.path));
            let copy = path.and_then(|p| Some((Store::open_for_file(&p).ok()?, p)));
            return Ok(Shared { url, doc_id, copy });
        }
        let file = PathBuf::from(target);
        let store = Store::open_for_file(&file)?;
        let name = remote.unwrap_or("origin");
        let remote = cli::read_remote(&store, name)?;
        cli::validate_server_url(&remote.url, &format!("remote '{name}'"))?;
        if remote.doc_id.is_empty() {
            bail!("remote '{name}' has no document, so there is nothing to delete");
        }
        Ok(Shared {
            url: remote.url,
            doc_id: remote.doc_id,
            copy: Some((store, file)),
        })
    }

    /// The share URL, for people to read.
    fn display(&self) -> String {
        let url = redact_url_userinfo(self.url.trim_end_matches('/'));
        printable(&format!("{url}/d/{}", self.doc_id)).to_string()
    }

    /// The document's owner key, if it is on this machine.
    async fn key(&self) -> Result<Option<OwnerKey>> {
        if let Some(key) = owner_keys::find(&self.url, &self.doc_id)? {
            return Ok(Some(key));
        }
        // One whose reply was lost: the server knows its document.
        for sent in owner_keys::unmatched(&self.url)? {
            let found = owner_keys::document_of(&cli::graphql_url(&self.url), &sent.key).await;
            match found {
                Ok(Some(id)) if id == self.doc_id => return Ok(Some(sent.key)),
                Ok(_) => {}
                Err(e) if e.is::<DocumentDeleted>() => {}
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }

    /// Delete it from the server. Returns false if it already was.
    async fn delete(&self, key: &OwnerKey) -> Result<bool> {
        let variables = json!({ "id": self.doc_id, "ownerKey": key.expose() });
        let url = cli::graphql_url(&self.url);
        let answer = cli::graphql_post(&url, remote_api::DELETE_DOCUMENT, variables).await;
        let answer = answer.and_then(|data| {
            let id = data.pointer("/deleteDocument/id").and_then(Value::as_str);
            anyhow::ensure!(
                id == Some(&self.doc_id),
                "the server didn't confirm the deletion"
            );
            Ok(true)
        });
        match answer {
            Err(e) if e.is::<DocumentDeleted>() => Ok(false),
            Err(e) if e.is::<OwnerKeyRefused>() => Err(e),
            // Also after a lost reply.
            Err(e) => bail!(
                "{e:#}\n  hint: the document may have been deleted all the same; run the command \
                 again to find out"
            ),
            deleted => deleted,
        }
    }

    /// Stop syncing the copies here, and forget the key.
    fn clean_up(&self, key: &OwnerKey) -> Result<()> {
        // For other copies on this machine.
        cli::note_deleted(&self.url, &self.doc_id);
        if let Some((store, _)) = &self.copy {
            self.remove_remotes(store)
                .context("the document was deleted, but its remote is still in the config")?;
            index::upsert(&store.working_copy_path(), &store.stem, None, None);
        }
        owner_keys::forget(key).context("the document was deleted, but its key is still there")
    }

    fn remove_remotes(&self, store: &Store) -> Result<()> {
        let _guard = store.lock()?;
        for (name, remote) in store.read_config()?.remotes {
            if remote.doc_id == self.doc_id && cli::same_server_url(&remote.url, &self.url) {
                store.remove_remote(&name)?;
            }
        }
        Ok(())
    }
}

pub(crate) async fn run(target: &str, remote: Option<&str>, yes: bool, quiet: bool) -> Result<()> {
    let shared = Shared::find(target, remote)?;
    let name = shared.display();
    let Some(key) = shared.key().await? else {
        bail!(
            "the owner key of {name} isn't in {}. Only whoever shared a document has its key, and \
             nobody can delete it without\n  hint: if you shared it from another computer, run \
             this there, or copy the key from that computer's file",
            owner_keys::display_path()
        );
    };
    if !yes {
        let stdin = std::io::stdin();
        let is_tty = stdin.is_terminal() && std::io::stderr().is_terminal();
        let file = shared.copy.as_ref().map(|(_, file)| file.as_path());
        confirm(&name, file, is_tty, &mut stdin.lock())?;
    }
    let was_there = shared.delete(&key).await?;
    shared.clean_up(&key)?;
    if !quiet {
        match was_there {
            true => println!("Deleted {name}"),
            false => println!("{name} had already been deleted"),
        }
        println!("{COPIES_REMAIN}.");
        if let Some((_, file)) = &shared.copy {
            println!("{} and its history are still here.", file.display());
        }
    }
    Ok(())
}

/// Ask before the document `name` is deleted.
fn confirm(name: &str, file: Option<&Path>, is_tty: bool, input: &mut dyn BufRead) -> Result<()> {
    if !is_tty {
        bail!("refusing to delete {name} without confirmation; pass --yes to delete it");
    }
    eprintln!("This deletes {name} for everyone, and can't be undone.");
    eprintln!("{COPIES_REMAIN}.");
    if let Some(file) = file {
        eprintln!("{} and its history stay here.", file.display());
    }
    eprint!("Delete it from the server? [y/N] ");
    std::io::stderr().flush().ok();
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        bail!("cancelled; nothing was deleted");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_only_a_yes_deletes() {
        let ask = |is_tty, answer: &str| {
            confirm(
                "https://x/d/1",
                None,
                is_tty,
                &mut answer.to_string().as_bytes(),
            )
        };
        assert!(ask(true, "y\n").is_ok() && ask(true, " YES \n").is_ok());
        for answer in ["", "\n", "n\n", "yep\n"] {
            assert!(ask(true, answer).is_err(), "{answer:?}");
        }
        let err = ask(false, "y\n").unwrap_err().to_string();
        assert!(err.contains("--yes"), "{err}");
    }
}
