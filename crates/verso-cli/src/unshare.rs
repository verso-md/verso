//! `verso unshare`: deletes a document from its server with the owner key
//! ([`crate::owner_keys`]). What is on this machine stays, except the remote in
//! the document's config, so that the document can be shared anew.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use verso_core::store::{RemoteConfig, Store};

use crate::cli::{self, DocumentDeleted, LimitReached, OwnerKeyRefused, Redirected};
use crate::owner_keys::{self, OwnerKey, Saved};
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
    async fn find(target: &str, remote: Option<&str>) -> Result<Self> {
        if cli::is_verso_url(target) {
            if remote.is_some() {
                bail!("cannot specify both a URL and a remote name");
            }
            let (url, doc_id, _) = cli::parse_verso_url(target)?;
            // Not needed to delete the document.
            let entry = index::find_local_copy(&url, &doc_id, &mut Vec::new());
            let path = entry.ok().flatten().map(|e| PathBuf::from(e.path));
            let copy = path.and_then(|p| Some((Store::open_for_file(&p).ok()?, p)));
            let mut shared = Shared { url, doc_id, copy };
            // It can be a document of another server with the same ID.
            let remotes = |store: &Store| shared.remotes(store).unwrap_or_default();
            if (shared.copy.as_ref()).is_some_and(|(store, _)| remotes(store).is_empty()) {
                shared.copy = None;
            }
            return Ok(shared);
        }
        let file = PathBuf::from(target);
        let store = Store::open_for_file(&file)?;
        let name = remote.unwrap_or("origin");
        let found = match cli::read_remote(&store, name) {
            Ok(remote) => {
                // First, so that a misleading URL is always refused.
                cli::validate_server_url(&remote.url, &format!("remote '{name}'"))?;
                match remote.doc_id.is_empty() {
                    true => Err(anyhow::anyhow!(
                        "remote '{name}' has no document, so there is nothing to delete"
                    )),
                    false => Ok(remote),
                }
            }
            missing => missing,
        };
        let remote = match found {
            Ok(found) => found,
            // Not for a name that could be mistyped.
            Err(e) if remote.is_some() => return Err(e),
            Err(e) => return Self::find_by_key(store, file, e).await,
        };
        Ok(Shared {
            url: remote.url,
            doc_id: remote.doc_id,
            copy: Some((store, file)),
        })
    }

    /// The document that this very copy, which has no remote for it, was shared as,
    /// from its owner key: the reply to `verso share` or `verso unshare` was lost.
    /// Fails with `no_remote` if there is no such key.
    async fn find_by_key(store: Store, file: PathBuf, no_remote: anyhow::Error) -> Result<Self> {
        let local_id = index::local_id_of(&store).ok().flatten();
        let copy = owner_keys::Copy {
            store: &store,
            name: "",
            local_id: local_id.as_deref(),
        };
        let remotes = store.read_config()?.remotes;
        // The user can still name those with `--remote`.
        let has_remote = |saved: &Saved| {
            remotes.values().any(|remote| {
                Some(&remote.doc_id) == saved.doc_id.as_ref()
                    && cli::same_server_url(&remote.url, &saved.url)
            })
        };
        let head = store.read_head()?.unwrap_or_default();
        let (mut found, mut was_asked, mut notes) = (Vec::new(), false, Vec::new());
        let mut is_unsure = false;
        for saved in owner_keys::not_deleted()? {
            let is_this = copy.is_of(&saved);
            if is_this && !has_remote(&saved) {
                was_asked = true;
                match document_with(&saved).await {
                    Ok(Some(doc_id)) => found.push((saved.url, doc_id)),
                    Ok(None) => {}
                    Err(e) => {
                        is_unsure = true;
                        let e = e.context("could not find out what this file was shared as");
                        notes.push(format!("{:#}", redirected_hint(e)));
                    }
                }
            } else if !is_this
                && saved.doc_id.is_none()
                && cli::has_shared_revision(&store, &saved, &head).unwrap_or(false)
                && owner_keys::is_supported(&cli::graphql_url(&saved.url))
                    .await
                    .unwrap_or(false)
            {
                notes.extend(cli::share_of_another_copy(&saved.url, &saved.key).await);
            }
        }
        // Another line can have the same key, if two files were joined.
        found.sort();
        found.dedup();
        for note in &notes {
            eprintln!("note: {note}");
        }
        let mut found: Vec<_> = found
            .into_iter()
            .map(|(url, doc_id)| Shared {
                url,
                doc_id,
                copy: None,
            })
            .collect();
        if found.len() > 1 || (is_unsure && !found.is_empty()) {
            let links: Vec<_> = found.iter().map(|s| s.display()).collect();
            bail!(
                "this file may have been shared as more than one document:\n  {}\n  hint: run `verso \
                 unshare` with the link of the one to delete",
                links.join("\n  ")
            );
        }
        match found.pop() {
            Some(shared) => Ok(Shared {
                copy: Some((store, file)),
                ..shared
            }),
            None if !notes.is_empty() => bail!("nothing was deleted; see above"),
            None if was_asked => bail!(
                "nothing to delete: the server has no document from the earlier `verso share` of \
                 this file"
            ),
            None => Err(no_remote),
        }
    }

    /// The share URL, for people to read. Its server is the one that requests go
    /// to; no request can go to a URL that can't be parsed.
    fn display(&self) -> String {
        let url = cli::url_without_userinfo(&self.url).unwrap_or_default();
        printable(&format!("{url}/d/{}", self.doc_id)).to_string()
    }

    /// The document's owner key, if it is on this machine.
    async fn key(&self) -> Result<Option<Saved>> {
        let known = owner_keys::find(&self.url, &self.doc_id)?;
        let unmatched = match known {
            Some(_) => Vec::new(),
            None => owner_keys::unmatched_or_deleted(&self.url)?,
        };
        if known.is_none() && unmatched.is_empty() {
            return Ok(None);
        }
        // Before any key is sent.
        let url = cli::graphql_url(&self.url);
        if !owner_keys::is_supported(&url).await? {
            bail!(
                "the server doesn't have owner keys, so verso can't delete {} from it",
                self.display()
            );
        }
        // One whose reply was lost: the server knows its document.
        for sent in unmatched {
            match owner_keys::document_of(&url, &sent.key).await {
                Ok(Some(id)) if id == self.doc_id => return Ok(Some(sent)),
                Ok(_) => {}
                Err(e) if e.is::<DocumentDeleted>() => {}
                Err(e) => return Err(e),
            }
        }
        Ok(known)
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
            Err(e) if is_nothing_deleted(&e) => Err(e),
            // Also after a lost reply.
            Err(e) => bail!(
                "{e:#}\n  hint: the document may have been deleted all the same; run the command \
                 again to find out"
            ),
            deleted => deleted,
        }
    }

    /// Stop syncing the copies here, and note that the key is used up.
    fn clean_up(&self, key: &OwnerKey) -> Result<()> {
        // For other copies on this machine.
        cli::note_deleted(&self.url, &self.doc_id);
        if let Some((store, _)) = &self.copy {
            self.remove_remotes(store)
                .context("the document was deleted, but its remote is still in the config")?;
            let path = store.working_copy_path();
            // Or a pull from the old link would add the remote again.
            if let Err(e) = index::forget_remote(&path, &self.url, &self.doc_id) {
                eprintln!("warning: could not update the document index: {e:#}");
            }
            index::upsert(&path, &store.stem, None, None);
        }
        if let Err(e) = owner_keys::note_deleted(key) {
            // Harmless: only this document has the key.
            eprintln!("warning: could not save that the document was deleted: {e:#}");
        }
        Ok(())
    }

    fn remove_remotes(&self, store: &Store) -> Result<()> {
        let _guard = store.lock()?;
        for name in self.remotes(store)? {
            store.remove_remote(&name)?;
        }
        Ok(())
    }

    /// The names of the remotes of `store` that are this document.
    fn remotes(&self, store: &Store) -> Result<Vec<String>> {
        let remotes = store.read_config()?.remotes.into_iter();
        let is_this = |remote: &RemoteConfig| {
            remote.doc_id == self.doc_id && cli::same_server_url(&remote.url, &self.url)
        };
        let of_this = remotes.filter(|(_, remote)| is_this(remote));
        Ok(of_this.map(|(name, _)| name).collect())
    }
}

/// Whether the server clearly refused to delete the document.
fn is_nothing_deleted(e: &anyhow::Error) -> bool {
    e.is::<OwnerKeyRefused>() || e.is::<LimitReached>() || e.is::<Redirected>()
}

/// The ID of the document of `saved`, which the server is asked for if it isn't
/// saved. `None` if there is none.
async fn document_with(saved: &Saved) -> Result<Option<String>> {
    if saved.doc_id.is_some() {
        return Ok(saved.doc_id.clone());
    }
    let url = cli::graphql_url(&saved.url);
    if !owner_keys::is_supported(&url).await? {
        bail!("the server doesn't have owner keys any more");
    }
    match owner_keys::document_of(&url, &saved.key).await {
        Err(e) if e.is::<DocumentDeleted>() => Ok(None),
        answer => answer,
    }
}

pub(crate) async fn run(target: &str, remote: Option<&str>, yes: bool, quiet: bool) -> Result<()> {
    let shared = Shared::find(target, remote).await?;
    let name = shared.display();
    let Some(saved) = shared.key().await.map_err(redirected_hint)? else {
        bail!(
            "the owner key of {name} isn't in {}. Only whoever shared a document has its key, and \
             verso can't delete it without. Documents that were shared with an older verso, or \
             on a server without owner keys, have no key\n  hint: if you shared it from another \
             computer, run this there, or copy the key from that computer's file",
            owner_keys::display_path()
        );
    };
    let key = &saved.key;
    let shared_as = shared_as(&saved);
    // A link says itself which document it means. The config of a file can name
    // any, also if it came from somebody else.
    let other_file = match &shared.copy {
        Some((store, file)) if !cli::is_verso_url(target) => {
            let local_id = index::local_id_of(store).ok().flatten();
            let is_it = local_id.is_some() && local_id == saved.local_id;
            (!is_it).then_some(file)
        }
        _ => None,
    };
    if let Some(file) = other_file {
        let file = shown_path(file);
        let why = format!(
            "{file} isn't known as the file that {name} was shared from, or was moved since. \
             {shared_as}"
        );
        if yes {
            // Quoted, as the URL can come from somebody else's config.
            let command = cli::verso_command(&["unshare", "--yes"], &[&name], cfg!(windows));
            bail!("{why}\n  hint: if that is the document to delete, run `{command}`");
        }
        eprintln!("warning: {why}");
    }
    if !yes {
        let stdin = std::io::stdin();
        let is_tty = stdin.is_terminal() && std::io::stderr().is_terminal();
        let file = shared.copy.as_ref().map(|(_, file)| file.as_path());
        confirm(&name, &shared_as, file, is_tty, &mut stdin.lock())?;
    }
    let is_new = saved.doc_id.is_none();
    if is_new {
        // Before the deletion, whose reply can be lost too. The server then no
        // longer says which document it was.
        owner_keys::set_document(key, &shared.doc_id)?;
    }
    let deleted = shared.delete(key).await;
    if is_new && deleted.as_ref().is_err_and(is_nothing_deleted) {
        // `verso share` has to find it, which it doesn't once the ID is known.
        if let Err(e) = owner_keys::forget_document(key) {
            eprintln!("warning: {e:#}");
        }
    }
    let was_there = deleted.map_err(redirected_hint)?;
    shared.clean_up(key)?;
    if !quiet {
        match was_there {
            true => println!("Deleted {name}"),
            false => println!("{name} had already been deleted"),
        }
        println!("{shared_as}");
        println!("{COPIES_REMAIN}.");
        if let Some((_, file)) = &shared.copy {
            println!("{} and its history are still here.", shown_path(file));
        }
    }
    Ok(())
}

/// How to go on after [`Redirected`]. Other errors stay as they are.
fn redirected_hint(e: anyhow::Error) -> anyhow::Error {
    if !e.is::<Redirected>() {
        return e;
    }
    anyhow::anyhow!(
        "{e:#}. Nothing was deleted\n  hint: if you know that the server has moved there, change \
         `url` in the document's line of {}, and run `verso unshare` with the document's link \
         at the new address",
        owner_keys::display_path()
    )
}

/// Without what a terminal acts on, which could hide what is being deleted.
fn shown_path(file: &Path) -> String {
    printable(&file.to_string_lossy()).to_string()
}

/// What was shared, from the key's entry. The file at hand can't be trusted for
/// that: a folder from somebody else can name any document in its config.
fn shared_as(saved: &Saved) -> String {
    let name = saved.name.as_deref().map(|name| format!(" as {name}"));
    let date = saved.created_at.as_deref().and_then(|at| at.get(..10));
    let date = date.map(|date| format!(" on {date}"));
    let how = name.unwrap_or_default() + &date.unwrap_or_default();
    printable(&format!("You shared it{how}.")).to_string()
}

/// Ask before the document `name`, which was `shared_as`, is deleted.
fn confirm(
    name: &str,
    shared_as: &str,
    file: Option<&Path>,
    is_tty: bool,
    input: &mut dyn BufRead,
) -> Result<()> {
    if !is_tty {
        bail!("refusing to delete {name} without confirmation; pass --yes to delete it");
    }
    eprintln!("This deletes {name} for everyone, and can't be undone.");
    eprintln!("{shared_as}");
    eprintln!("{COPIES_REMAIN}.");
    if let Some(file) = file {
        eprintln!("{} and its history stay here.", shown_path(file));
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
    fn test_the_question_says_what_was_shared() {
        let saved = |name: Option<&str>, at: Option<&str>| {
            let key = format!("verso_owner_{}", "0".repeat(64));
            Saved::of(&json!({ "key": key, "name": name, "created_at": at })).unwrap()
        };
        let text = shared_as(&saved(Some("plan.md"), Some("2026-12-29T10:00:00Z")));
        assert_eq!(text, "You shared it as plan.md on 2026-12-29.");
        assert!(!shared_as(&saved(Some("a\x1b[2J.md"), None)).contains('\x1b'));
        assert_eq!(shared_as(&saved(None, Some("é"))), "You shared it.");
    }

    #[test]
    fn test_a_file_name_cannot_hide_what_is_deleted() {
        let shown = shown_path(Path::new("a\x1b[2J\r\nb.md"));
        assert!(!shown.contains(char::is_control), "{shown:?}");
        assert!(
            shown.starts_with('a') && shown.ends_with("b.md"),
            "{shown:?}"
        );
    }

    #[test]
    fn test_only_a_yes_deletes() {
        let ask = |is_tty, answer: &str| {
            confirm(
                "https://x/d/1",
                "You shared it.",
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
