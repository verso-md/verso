//! The `Sync:` line of `verso status`: whether background sync is held back,
//! why, and how to change that. Only from what is on this machine, so it works
//! without the daemon, and is what a running one goes by too.
//!
//! The words are those of the home page (`syncStatusOf` in
//! `ui/src/lib/liveDocuments.ts`); keep the two alike. One state differs: for
//! a document kept local whose remote this machine never used, the home page
//! says "not uploading", as [`UploadState::KeptLocal`] is all it knows.

use anyhow::Result;
use std::path::Path;
use verso_core::store::{Config, Store};

use crate::catalog::UploadState;
use crate::cli::{config_display, file_and_remote, quote_for_shell, verso_command};
use crate::settings::redacted;
use crate::sync::SyncTarget;
use crate::terminal::printable;
use crate::{consent, index, serve};

/// The line for the document in `store`, which the user knows as `file`.
pub(crate) fn of(store: &Store, file: &Path) -> String {
    match describe(store, file) {
        // A remote's name and URL can come with a copy of the document.
        Ok(state) => format!("Sync: {}", printable(&state)),
        // Not a failure: the rest of the status is still true.
        Err(e) => format!("Sync: unknown ({})", printable(&format!("{e:#}"))),
    }
}

/// If several things hold it back, says the one to change first.
fn describe(store: &Store, file: &Path) -> Result<String> {
    let name = file.to_string_lossy();
    let command = |words: &[&str]| verso_command(words, &[&name], cfg!(windows));
    // Without the cause: a parse error has the line it is about, which can be a
    // URL with a password.
    let config = store.read_config().map_err(|e| anyhow::anyhow!("{e}"))?;
    let Some(target) = SyncTarget::of(&config) else {
        let (what, share) = match serve::default_remote(&config) {
            None => ("No remote".to_string(), command(&["share"])),
            // Another remote may have a document, but isn't synced with.
            Some((remote, ..)) => {
                let what = format!("The remote '{remote}' has no document");
                // Without the option, `share` uses `origin`, or a default server.
                let option = format!("--remote={}", quote_for_shell(&remote, cfg!(windows)));
                let share = match remote.as_str() {
                    "origin" => command(&["share"]),
                    _ => command(&["share", &option]),
                };
                (what, share)
            }
        };
        return Ok(format!(
            "not syncing. {what}. To share the document, run: {share}"
        ));
    };
    if index::is_archived(store)? {
        return Ok(
            "not syncing. Archived. To unarchive it, open the home page with: verso open".into(),
        );
    }
    let url = redacted(&target.url);
    let consent = consent::of(&target.url, &target.doc_id)?;
    let state = UploadState::of(&target, consent);
    if state != UploadState::Deleted && index::is_excluded(store, Some(&config))? {
        let include = command(&["daemon", "include"]);
        return Ok(format!(
            "paused. Excluded from syncing. To sync it again, run: {include}"
        ));
    }
    let allow = command(&["daemon", "allow"]);
    Ok(match state {
        UploadState::Allowed => {
            format!("on. While the daemon runs, it syncs the document with {url}")
        }
        UploadState::Held => format!("not uploading. Uploads not allowed yet; run: {allow}"),
        UploadState::UnknownRemote => format!(
            "not syncing. This machine hasn't used {url} for this document before. \
             To sync with it, run: {allow}"
        ),
        UploadState::KeptLocal => {
            // Without having used the remote, nothing is brought in either.
            let what = match consent.may_contact() {
                true => "not uploading",
                false => "not syncing",
            };
            format!(
                "{what}. Changes made here stay on this machine, as you chose. \
                 To allow uploads, run: {allow}"
            )
        }
        UploadState::Deleted => format!(
            "not syncing. The document was deleted from {url}. This copy and its history stay here"
        ),
        UploadState::Off => {
            let push = verso_command(
                &["push"],
                &file_and_remote(&name, &target.name),
                cfg!(windows),
            );
            format!(
                "not uploading. {} has auto_push = false in {}. To send changes, run: {push}",
                auto_push_setter(&config, &target.name),
                config_display(file)
            )
        }
    })
}

/// What turned `auto_push` off for the remote `name`.
fn auto_push_setter(config: &Config, name: &str) -> String {
    match config.remotes.get(name).and_then(|r| r.auto_push) {
        Some(_) => format!("The remote '{name}'"),
        None => "The document".to_string(),
    }
}
