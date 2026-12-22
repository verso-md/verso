//! Syncing one document with its remote, safely enough to run unattended
//! (protocol §2.2, background sync). Used by the daemon's `syncDocument`
//! mutation and `verso daemon sync`, and by `verso serve --sync`.
//!
//! A sync fetches from the remote with no lock held ([`crate::cli::fetch_pull`]),
//! then takes the store's lock and decides what to do from the state it finds
//! then, not the state before the fetch ([`apply`]): a commit, or an edit to
//! the `.md` file, may have landed meanwhile. The rules:
//!
//! - Uncommitted edits are never overwritten, and `HEAD` doesn't move while
//!   there are any. When the remote has revisions to bring in, they are
//!   stored, and the document is [`SyncState::RemoteAhead`]. Its comments and
//!   suggestions carry anchors into those revisions, so they are not written
//!   either: they are returned, for the daemon to hold in memory, until a
//!   later sync can merge.
//! - The `.md` file is replaced only if it still holds what was read under
//!   the lock, by atomic rename ([`crate::ops::replace_working_copy`]).
//! - Diverged histories are merged when the working copy is clean, except
//!   unrelated ones, and, with `[merge] auto_resolve = false`, ones whose
//!   edits overlap. Those stop at [`SyncState::Conflict`]. Conflict markers
//!   are never written.
//! - Only committed state is pushed. A push the server refuses as not a
//!   fast-forward starts the sync again, a few times at most.

use anyhow::{Context, Result};
use async_graphql::Enum;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use verso_core::annotations::{compute_comments_digest, merge_annotations};
use verso_core::canon;
use verso_core::store::Store;

use crate::cli::{self, AssetsMode};
use crate::ops;
use crate::serve::{self, PreparedMerge};

/// How many times a sync is tried when its push loses a race with another.
const MAX_ATTEMPTS: usize = 3;

/// Where a document stands with its remote after a sync.
#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SyncState {
    /// The remote has nothing this replica hasn't brought in.
    Synced,
    /// The remote has revisions that weren't brought in, as the file has
    /// uncommitted edits. Commit them and sync again to merge.
    RemoteAhead,
    /// The remote's revisions can't be merged automatically. Merge them with
    /// `verso merge`.
    Conflict,
}

/// What a sync did to the local `HEAD`.
#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeadChange {
    Unchanged,
    FastForward,
    /// A new `verso-merge` revision of the local and remote ones.
    Merge,
}

/// The outcome of [`sync_document`].
#[derive(Debug, Clone)]
pub(crate) struct SyncReport {
    pub(crate) state: SyncState,
    pub(crate) change: HeadChange,
    /// The local `HEAD` afterwards.
    pub(crate) head: Option<String>,
    /// The remote's `HEAD` as last seen: after the push, if there was one.
    /// `None` for a remote document with no revisions yet.
    pub(crate) remote_head: Option<String>,
    pub(crate) pushed: bool,
    /// Overlapping edits a merge settled by last-writer-wins.
    pub(crate) lww_count: usize,
    /// Asset files both sides changed, which a merge settled by
    /// last-writer-wins, keeping the later revision's bytes.
    pub(crate) asset_conflict_count: usize,
    /// Why the document is `RemoteAhead` or `Conflict`.
    pub(crate) message: Option<String>,
    /// Why `HEAD`'s asset files couldn't all be written, if they couldn't.
    /// The next sync tries again when given `asset_retry`.
    pub(crate) asset_restore_error: Option<String>,
    /// Set along with `asset_restore_error`.
    pub(crate) asset_retry: Option<AssetRetry>,
    /// The name and email of `[author]` in this replica's config, which its
    /// contributor record holds too, if it has one.
    pub(crate) author: Option<(String, String)>,
    /// For `RemoteAhead` and `Conflict`: the remote's comments and
    /// suggestions that are new or newer than the local ones, not written.
    pub(crate) staged: Vec<Value>,
}

/// `HEAD`'s asset files that a sync couldn't write, for a later one to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AssetRetry {
    /// `HEAD` before the sync, if there was one. A file that still holds
    /// that revision's bytes hasn't been edited, so it is replaced.
    old_head: Option<String>,
}

/// The decision [`apply`] made, and whether there is anything to push.
#[derive(Debug)]
pub(crate) struct Applied {
    pub(crate) report: SyncReport,
    pub(crate) push: bool,
    /// All there is to push is contributors' names and emails.
    pub(crate) contributors_only: bool,
}

/// Context on an error from a sync that failed while pushing.
#[derive(Debug)]
struct PushFailed;

impl std::fmt::Display for PushFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("push failed")
    }
}

/// Whether a sync failed with `e` while pushing.
pub(crate) fn is_push_failure(e: &anyhow::Error) -> bool {
    e.is::<PushFailed>()
}

/// How [`sync_document_with`] differs from a sync the user asked for.
#[derive(Default)]
pub(crate) struct SyncOptions<'a> {
    /// From the previous sync's report.
    pub(crate) asset_retry: Option<AssetRetry>,
    /// This replica's author, once a sync has pushed it. While it stays the
    /// same, nothing is pushed when contributors' names and emails are all
    /// there is to push; they go with the next push of anything else. For a
    /// caller that syncs repeatedly: two replicas whose author has the same
    /// email but different names would otherwise overwrite each other's name
    /// forever.
    pub(crate) pushed_author: Option<(String, String)>,
    /// Held while a fetch is applied and `on_applied` runs, but not during
    /// network requests, so that what `on_applied` announces is in order
    /// with what other holders of the lock do.
    pub(crate) write_lock: Option<&'a tokio::sync::Mutex<()>>,
}

/// Sync the document in `store` with the remote named `remote_name`. The
/// remote's config is read once, so every fetch and push of the sync goes to
/// the same server and document. With `asset_retry`, asset files that a
/// previous sync couldn't write are written even when `HEAD` doesn't move.
pub(crate) async fn sync_document(
    store: &Store,
    remote_name: &str,
    asset_retry: Option<AssetRetry>,
) -> Result<SyncReport> {
    let options = SyncOptions {
        asset_retry,
        ..Default::default()
    };
    sync_document_with(store, remote_name, options, |_| {}).await
}

/// [`sync_document`], with `options`. Calls `on_applied` each time a fetch
/// has been applied, before any push, with that fetch's own report: `HEAD`
/// may have moved, whether or not the rest of the sync succeeds.
pub(crate) async fn sync_document_with(
    store: &Store,
    remote_name: &str,
    mut options: SyncOptions<'_>,
    mut on_applied: impl FnMut(&SyncReport),
) -> Result<SyncReport> {
    let remote = cli::run_blocking_sync(|| cli::read_remote(store, remote_name))?;
    let mut earlier: Option<SyncReport> = None;
    for attempt in 1..=MAX_ATTEMPTS {
        let pulled = cli::fetch_pull(store, remote_name, Some(&remote), &AssetsMode::All).await?;
        let guard = match options.write_lock {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        let Applied {
            mut report,
            push,
            contributors_only,
        } = cli::run_blocking_sync(|| apply(store, &pulled, options.asset_retry.as_ref()))?;
        on_applied(&report);
        drop(guard);
        options.asset_retry = report.asset_retry.clone();
        // A merge or fast-forward on an earlier attempt still happened.
        if let Some(earlier) = earlier.take() {
            if report.change == HeadChange::Unchanged {
                report.change = earlier.change;
            }
            report.lww_count += earlier.lww_count;
            report.asset_conflict_count += earlier.asset_conflict_count;
        }
        let already_pushed = report.author.is_some() && report.author == options.pushed_author;
        if !push || (contributors_only && already_pushed) {
            return Ok(report);
        }
        let server_head = report.remote_head.clone();
        match cli::push_from_server_head(store, &remote, server_head, true).await {
            Ok(pushed) => {
                report.pushed = !pushed.already_up_to_date;
                report.remote_head = Some(pushed.server_head);
                return Ok(report);
            }
            Err(e) if is_not_fast_forward(&e) && attempt < MAX_ATTEMPTS => {
                earlier = Some(report);
            }
            Err(e) => return Err(e.context(PushFailed)),
        }
    }
    unreachable!("the last attempt returns")
}

/// Whether the server refused a push because it has revisions this one
/// lacks. Matches the hosted server's message.
fn is_not_fast_forward(e: &anyhow::Error) -> bool {
    format!("{e:#}").contains("not a fast-forward")
}

/// Save a fetched `pull` result into `store` and bring the document up to
/// the remote where that is safe. Takes the store's lock, and decides from
/// `HEAD`, the working copy and the annotations as they are under it.
/// With `asset_retry`, first writes the asset files that sync couldn't.
pub(crate) fn apply(
    store: &Store,
    pulled: &Value,
    asset_retry: Option<&AssetRetry>,
) -> Result<Applied> {
    let _guard = store.lock()?;
    let remote_head = pulled
        .get("head")
        .and_then(Value::as_str)
        .filter(|h| !h.is_empty())
        .map(str::to_string);

    // Revisions and blobs are content-addressed and nothing points at them
    // until HEAD does, so they are stored whatever happens next. So are
    // contributors, which are keyed by ID and don't depend on HEAD.
    cli::store_pulled_revisions(store, pulled)?;
    // This replica's own author keeps the name and email it has here, so a
    // rename made here is pushed rather than undone by the remote's record.
    let config = store.read_config()?;
    let own = config.author.as_ref().map(|a| {
        let id = a.contributor_id.clone();
        id.unwrap_or_else(|| verso_core::objects::compute_contributor_id(&a.email))
    });
    let annotations = cli::accept_pulled_records(store, pulled, own.as_deref())?;
    let author = config.author.map(|a| (a.name, a.email));
    if let (Some(id), Some(author)) = (&own, &author) {
        reconcile_author(store, id, author)?;
    }
    let blobs = pulled
        .get("assetBlobs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for warning in cli::store_pulled_assets(store, blobs)? {
        cli::warn_once(warning);
    }

    let head = store.read_head()?;
    let seen = store.read_working_copy_if_exists()?;
    let mut report = SyncReport {
        state: SyncState::Synced,
        change: HeadChange::Unchanged,
        head: head.clone(),
        remote_head: remote_head.clone(),
        pushed: false,
        lww_count: 0,
        asset_conflict_count: 0,
        message: None,
        asset_restore_error: None,
        asset_retry: None,
        author,
        staged: Vec::new(),
    };
    // Before looking for uncommitted edits: a file still holding the old
    // revision's bytes would look like one.
    if let (Some(retry), Some(h)) = (asset_retry, &head) {
        restore_assets(store, retry.old_head.as_deref(), h, &mut report);
    }

    // A remote document with no revisions yet has nothing to bring in.
    let Some(remote_head) = remote_head else {
        cli::append_merged_annotations(store, &annotations)?;
        let push = head.is_some();
        return Ok(Applied {
            report,
            push,
            contributors_only: false,
        });
    };
    let behind = match &head {
        None => true,
        Some(h) if *h == remote_head || cli::is_ancestor(store, &remote_head, h)? => {
            // Nothing to bring into the text: the annotations' anchors can
            // be moved to HEAD even with uncommitted edits, which they
            // don't depend on.
            cli::append_merged_annotations(store, &annotations)?;
            reanchor(store, h)?;
            return applied(store, report, h, &remote_head, pulled);
        }
        Some(h) => cli::is_ancestor(store, h, &remote_head)?,
    };

    // Only now that there is something to bring in: this reads every asset
    // file HEAD tracks.
    if let Some(reason) = uncommitted_edits(store, head.as_deref(), seen.as_deref())? {
        return hold(store, report, &annotations, SyncState::RemoteAhead, reason);
    }
    // Clean: the working copy holds HEAD's text, or there is no HEAD and
    // nothing in it.
    let (new_head, text) = if behind {
        let rev = store.read_revision(&remote_head)?;
        let text = String::from_utf8(store.read_object(&rev.content_hash)?)
            .context("the remote revision's text is not valid UTF-8")?;
        report.change = HeadChange::FastForward;
        (remote_head.clone(), text)
    } else {
        let local = head.as_deref().expect("diverged from a HEAD");
        let text = canon::canonicalize(seen.as_deref().unwrap_or_default());
        let Some(merge) = serve::prepare_auto_merge(store, local, &remote_head, &text)? else {
            let reason = format!(
                "the remote's history is unrelated to this document's; to merge it anyway, run \
                 `{}` from the document's directory",
                merge_command(store, &["merge", "--allow-unrelated"], &remote_head)
            );
            return hold(store, report, &annotations, SyncState::Conflict, reason);
        };
        let PreparedMerge {
            revision,
            canonical,
            lww,
            asset_conflicts,
        } = merge;
        if (lww > 0 || asset_conflicts > 0) && !store.read_config()?.merge.auto_resolve {
            let mut overlaps = Vec::new();
            if lww > 0 {
                overlaps.push(format!("{lww} edit(s)"));
            }
            if asset_conflicts > 0 {
                overlaps.push(format!("{asset_conflicts} asset file(s)"));
            }
            let reason = format!(
                "{} overlap the remote's and [merge] auto_resolve is off; run `{}` from the \
                 document's directory",
                overlaps.join(" and "),
                merge_command(store, &["merge"], &remote_head)
            );
            return hold(store, report, &annotations, SyncState::Conflict, reason);
        }
        store.store_object(&revision.content_hash, canonical.as_bytes())?;
        store.store_revision(&revision)?;
        report.change = HeadChange::Merge;
        report.lww_count = lww;
        report.asset_conflict_count = asset_conflicts;
        (revision.rev_id, canonical)
    };

    // Before HEAD moves: if the file changed since it was read, it now has
    // edits of its own, and HEAD has to stay with them.
    match ops::replace_working_copy(store, seen.as_deref(), &text) {
        Ok(()) => {}
        Err(e) if ops::is_working_copy_changed(&e) => {
            report.change = HeadChange::Unchanged;
            report.lww_count = 0;
            report.asset_conflict_count = 0;
            let reason = "the file changed during the sync".to_string();
            return hold(store, report, &annotations, SyncState::RemoteAhead, reason);
        }
        Err(e) => return Err(e),
    }
    store.write_head(&new_head)?;
    restore_assets(store, head.as_deref(), &new_head, &mut report);
    cli::append_merged_annotations(store, &annotations)?;
    reanchor(store, &new_head)?;
    report.head = Some(new_head.clone());
    applied(store, report, &new_head, &remote_head, pulled)
}

/// Bring the asset files to `new_head`'s, from `old_head`'s. `HEAD` has
/// moved already, so a failure only goes in the report, with what a retry
/// needs.
fn restore_assets(store: &Store, old_head: Option<&str>, new_head: &str, report: &mut SyncReport) {
    let result = cli::restore_fast_forward_assets(store, old_head, new_head);
    report.asset_restore_error = result.err().map(|e| {
        let message = format!("failed to write asset files: {e:#}");
        cli::warn_once(message.clone());
        message
    });
    report.asset_retry = report.asset_restore_error.as_ref().map(|_| AssetRetry {
        old_head: old_head.map(str::to_string),
    });
}

/// Bring the contributor record `id` up to `author`, `[author]` in the
/// config, which may have been edited since the last commit. No record is
/// added: one that has written nothing here isn't published.
fn reconcile_author(store: &Store, id: &str, author: &(String, String)) -> Result<()> {
    let (name, email) = author;
    let contributors = store.read_contributors()?;
    let Some(known) = contributors.iter().find(|c| c.id == id) else {
        return Ok(());
    };
    if known.name != *name || known.email != *email {
        store.append_contributor(&verso_core::objects::Contributor {
            name: name.clone(),
            email: email.clone(),
            ..known.clone()
        })?;
    }
    Ok(())
}

/// Why the working copy can't be replaced, if it can't: the file or an
/// asset file has changes `HEAD` doesn't, or the file is gone. Without a
/// `HEAD`, only an empty file can be replaced.
fn uncommitted_edits(
    store: &Store,
    head: Option<&str>,
    seen: Option<&str>,
) -> Result<Option<String>> {
    let edited = || Some("the file has uncommitted edits; commit them to merge".to_string());
    let missing = || Some("the file is missing".to_string());
    let Some(head) = head else {
        return Ok(match seen {
            None => missing(),
            Some(text) => edited().filter(|_| !text.is_empty()),
        });
    };
    let Some(text) = seen else {
        return Ok(missing());
    };
    let rev = store.read_revision(head)?;
    if canon::content_hash(&canon::canonicalize(text)) != rev.content_hash {
        return Ok(edited());
    }
    // An image changed on disk is an edit too: replacing HEAD under it would
    // make the next commit record it over the remote's.
    let committed = String::from_utf8(store.read_object(&rev.content_hash)?)
        .context("HEAD's text is not valid UTF-8")?;
    let assets = ops::asset_status(store, &committed, &rev.assets)?;
    let changed: Vec<String> = assets.modified.into_iter().chain(assets.new).collect();
    if !changed.is_empty() {
        return Ok(Some(format!(
            "asset file(s) have uncommitted changes ({}); commit them to merge",
            changed.join(", ")
        )));
    }
    Ok(None)
}

/// Leave `HEAD`, the file and the annotations as they are, and report
/// `state`, with the remote annotations that would have been written.
fn hold(
    store: &Store,
    mut report: SyncReport,
    incoming: &[Value],
    state: SyncState,
    reason: String,
) -> Result<Applied> {
    let mut records = store.read_comments()?;
    let changed = merge_annotations(&mut records, incoming);
    report.staged = changed.into_iter().map(|i| records[i].clone()).collect();
    report.state = state;
    report.message = Some(reason);
    Ok(Applied {
        report,
        push: false,
        contributors_only: false,
    })
}

/// Move the comments' and suggestions' anchors to `head` (protocol §2.2).
/// The records are already saved, so a failure only warns.
fn reanchor(store: &Store, head: &str) -> Result<()> {
    let result = (|| -> Result<()> {
        let rev = store.read_revision(head)?;
        let text = String::from_utf8(store.read_object(&rev.content_hash)?)
            .context("HEAD's text is not valid UTF-8")?;
        cli::reanchor_comments_to_rev(store, &text, head, true)
    })();
    if let Err(e) = result {
        cli::warn_once(format!("failed to re-anchor comments to {head}: {e:#}"));
    }
    Ok(())
}

/// `report`, with whether the remote lacks something committed here:
/// revisions, comments and suggestions (by digest, protocol §4.4), or
/// contributors. Called once the remote's records are merged in, so any
/// difference is on this side.
fn applied(
    store: &Store,
    report: SyncReport,
    head: &str,
    remote_head: &str,
    pulled: &Value,
) -> Result<Applied> {
    let review_or_revisions = head != remote_head || review_differs(store, pulled)?;
    let contributors_only = !review_or_revisions && contributors_differ(store, pulled)?;
    Ok(Applied {
        report,
        push: review_or_revisions || contributors_only,
        contributors_only,
    })
}

fn review_differs(store: &Store, pulled: &Value) -> Result<bool> {
    let list = |field: &str| {
        let items = pulled.get(field).and_then(Value::as_array);
        items.map(Vec::as_slice).unwrap_or_default().to_vec()
    };
    // Merged, as the digest needs each ID at most once.
    let mut remote = Vec::new();
    merge_annotations(
        &mut remote,
        &[list("comments"), list("suggestions")].concat(),
    );
    Ok(compute_comments_digest(&store.read_comments()?) != compute_comments_digest(&remote))
}

fn contributors_differ(store: &Store, pulled: &Value) -> Result<bool> {
    let remote_contributors = pulled
        .get("contributors")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let known = |c: &verso_core::objects::Contributor| {
        remote_contributors.iter().any(|r| {
            r["id"] == c.id.as_str()
                && r["name"] == c.name.as_str()
                && r["email"] == c.email.as_str()
                && r["agent"].as_str() == c.agent.as_deref()
        })
    };
    Ok(!store.read_contributors()?.iter().all(known))
}

/// The command that merges `remote_head` by hand. Names the file without its
/// directory: `verso serve` shows this to anyone who can reach it.
fn merge_command(store: &Store, subcommand: &[&str], remote_head: &str) -> String {
    let file = format!("{}.md", store.stem);
    let rev = remote_head.get(..12).unwrap_or(remote_head);
    cli::verso_command(subcommand, &[&file, rev], cfg!(windows))
}

// ---------------------------------------------------------------------------
// In the daemon
// ---------------------------------------------------------------------------

/// The last sync of a document, as the daemon remembers it.
#[derive(Debug, Clone)]
pub(crate) struct LastSync {
    pub(crate) report: SyncReport,
    pub(crate) at: String,
}

/// The daemon's syncs: one at a time per document, and the last outcome of
/// each, including the remote annotations held back from it.
#[derive(Default)]
pub(crate) struct Syncer {
    /// Held while a document syncs.
    running: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    last: Mutex<HashMap<String, LastSync>>,
}

impl Syncer {
    /// The last sync of the document `id` that finished.
    pub(crate) fn last(&self, id: &str) -> Option<LastSync> {
        self.last.lock().unwrap().get(id).cloned()
    }

    /// Sync the document `id`, whose store is `store`, with its default
    /// remote (see [`serve::default_remote`]).
    pub(crate) async fn sync(&self, id: &str, store: &Store) -> Result<LastSync> {
        let slot = self
            .running
            .lock()
            .unwrap()
            .entry(id.to_string())
            .or_default()
            .clone();
        let _running = slot.lock().await;
        let config = cli::run_blocking_sync(|| store.read_config())?;
        let (remote, _, _) = serve::default_remote(&config).context(
            "the document has no remote (run `verso share` or `verso remote add` first)",
        )?;
        let asset_retry = self.last(id).and_then(|l| l.report.asset_retry);
        let report = sync_document(store, &remote, asset_retry).await?;
        let synced = LastSync {
            report,
            at: crate::time::now_iso8601(),
        };
        self.last
            .lock()
            .unwrap()
            .insert(id.to_string(), synced.clone());
        Ok(synced)
    }
}

#[cfg(test)]
pub(crate) mod tests;
