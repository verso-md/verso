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
//! - Nothing is pushed with `auto_push = false`; that is left to `verso push`.
//! - The daemon pushes only where the user agreed to it ([`crate::consent`]).
//! - Only committed state is pushed. A push the server refuses as not a
//!   fast-forward starts the sync again, a few times at most.

use anyhow::{Context, Result};
use async_graphql::{Enum, SimpleObject};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use verso_core::annotations::{compute_comments_digest, merge_annotations};
use verso_core::canon;
use verso_core::merge::AutoResolveStats;
use verso_core::store::Store;

use crate::cli::{self, AssetsMode};
use crate::consent::{self, Consent};
use crate::ops;
use crate::serve::{self, PreparedMerge};
use crate::terminal::printable;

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

/// Text that a merge's last-writer-wins resolutions discarded. All of them in
/// one merge go against the same side (spec §8.3.5).
#[derive(SimpleObject, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DiscardedText {
    /// The revision that still holds the text.
    pub(crate) rev_id: String,
    /// Overlapping edits settled against it. 1 if `wholeDocument`.
    pub(crate) lww_count: usize,
    /// Too many lines changed to combine the two sides, so the other side's
    /// whole document was kept, and none of this revision's edits (spec §8.2.1).
    pub(crate) whole_document: bool,
}

impl DiscardedText {
    /// `None` if the merge discarded nothing.
    pub(crate) fn from_stats(stats: &AutoResolveStats) -> Option<Self> {
        stats.lww_loser.as_ref().map(|loser| DiscardedText {
            rev_id: loser.clone(),
            lww_count: stats.lww,
            whole_document: stats.whole_document,
        })
    }
}

/// What to tell the user about text that merging `file` discarded, and how to
/// recover it. Empty if there is none.
pub(crate) fn describe_discarded(discarded: &[DiscardedText], file: &Path) -> String {
    let mut out = String::new();
    for d in discarded {
        if d.whole_document {
            out += &format!("  {}; check the result\n", cli::WHOLE_DOCUMENT_KEPT);
        } else {
            out += &format!(
                "  {} overlapping edit(s) kept the newer side's text; check the result\n",
                d.lww_count
            );
        }
        out += &cli::recovery_line(&d.rev_id, file);
    }
    if !out.is_empty() {
        out += &format!("  {}\n", crate::guide::hint("merge"));
    }
    out
}

/// The error for a sync of `store` that failed with `e` after merging. The
/// merge stands, and the next sync has nothing left to merge, so this is the
/// only chance to say what it discarded.
fn failed_after_merge(
    e: anyhow::Error,
    discarded: &[DiscardedText],
    store: &Store,
) -> anyhow::Error {
    if discarded.is_empty() {
        return e;
    }
    let details = describe_discarded(discarded, &store.working_copy_path());
    FailedAfterMerge {
        error: format!("{e:#}"),
        details: format!(
            "The remote's changes were merged before that:\n{}",
            details.trim_end()
        ),
        is_push: is_push_failure(&e),
    }
    .into()
}

/// The error of a sync that had changed the document before it failed.
#[derive(Debug)]
pub(crate) struct FailedAfterMerge {
    /// What went wrong, which can hold whatever the server answered.
    pub(crate) error: String,
    /// What was changed, and how to get back what it discarded.
    pub(crate) details: String,
    is_push: bool,
}

impl std::fmt::Display for FailedAfterMerge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}\n{}", self.error, self.details)
    }
}

impl std::error::Error for FailedAfterMerge {}

/// The error for a sync of `store` that failed with `e` after bringing the
/// file up to date but before moving `HEAD` to match.
fn failed_before_head_moved(
    e: anyhow::Error,
    discarded: &[DiscardedText],
    store: &Store,
) -> anyhow::Error {
    let details = describe_discarded(discarded, &store.working_copy_path());
    let details = format!(
        "The file already holds the text with the remote's changes. Where that differs from the \
         last commit, it now counts as uncommitted edits\n{details}"
    );
    FailedAfterMerge {
        error: format!("{e:#}"),
        details: details.trim_end().to_string(),
        is_push: false,
    }
    .into()
}

/// The outcome of [`sync_document_with`].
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
    /// There is something to push, but `auto_push` is off.
    pub(crate) unpushed: bool,
    /// There is something to push, but the user hasn't agreed to uploads from
    /// the daemon. Not set along with `unpushed`.
    pub(crate) held: bool,
    /// The digest of the local comments and suggestions, once the remote's
    /// were brought in.
    pub(crate) comments_digest: String,
    /// What each merge discarded by last-writer-wins, oldest first. A sync
    /// merges more than once when its push loses a race.
    pub(crate) discarded: Vec<DiscardedText>,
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
    /// The name and email of this replica's author ([`own_author_id`]), as in
    /// its contributor record. Without a record, those of `[author]` in the
    /// config. `None` if a push was withheld, which may have been to bring the
    /// remote this name.
    pub(crate) author: Option<(String, String)>,
    /// For `RemoteAhead` and `Conflict`: the remote's comments and
    /// suggestions that are new or newer than the local ones, not written.
    pub(crate) staged: Vec<Value>,
}

impl SyncReport {
    /// Overlapping edits settled by last-writer-wins.
    pub(crate) fn lww_count(&self) -> usize {
        self.discarded.iter().map(|d| d.lww_count).sum()
    }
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
    /// Why the sync has to stop, if something failed once `HEAD` had moved.
    /// `report` still says what changed, for the caller to announce first: a
    /// later sync won't repeat the merge.
    pub(crate) unfinished: Option<anyhow::Error>,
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
    let after_merge = e.downcast_ref::<FailedAfterMerge>();
    e.is::<PushFailed>() || after_merge.is_some_and(|f| f.is_push)
}

/// How [`sync_document_with`] differs from a sync the user asked for.
#[derive(Default)]
pub(crate) struct SyncOptions<'a> {
    /// From the previous sync's report: asset files it couldn't write are
    /// written even when `HEAD` doesn't move.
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
    /// The document's ID in the index, for the daemon: it only contacts and
    /// pushes to remotes it may ([`Consent`]), and once the document is
    /// excluded, pushes nothing more.
    pub(crate) local_id: Option<&'a str>,
}

/// Sync the document in `store` with the remote named `remote_name`. The
/// remote's config is read once, so every fetch and push of the sync goes to
/// the same server and document. If it has changed by the time of a push, or
/// pushing was turned off, the sync fails instead ([`ensure_may_push`]). With
/// an `asset_retry`, asset files that a previous sync couldn't write are
/// written even when `HEAD` doesn't move.
///
/// Calls `on_applied` each time a fetch has been applied, before any push,
/// with that fetch's own report: `HEAD` may have moved, whether or not the
/// rest of the sync succeeds.
pub(crate) async fn sync_document_with(
    store: &Store,
    remote_name: &str,
    mut options: SyncOptions<'_>,
    mut on_applied: impl FnMut(&SyncReport),
) -> Result<SyncReport> {
    let (remote, auto_push) = cli::run_blocking_sync(|| -> Result<_> {
        let remote = cli::read_remote(store, remote_name)?;
        let consent = consent::of(&remote.url, &remote.doc_id);
        // Any copy on this machine may have found out.
        if consent.as_ref().is_ok_and(|consent| consent.is_deleted) {
            return Err(cli::DocumentDeleted.into());
        }
        // The rest is only for the daemon.
        if options.local_id.is_some() {
            let consent = consent?;
            // Without a `doc_id` there is no document to sync with, which the
            // fetch reports.
            anyhow::ensure!(
                consent.may_contact() || remote.doc_id.is_empty(),
                "this machine hasn't used the document's remote ({}) before, so background sync \
                 leaves it alone\n  hint: to allow it, run `{}`",
                serve::redact_url_userinfo(&remote.url),
                allow_command(store)
            );
        }
        Ok((remote, store.read_config()?.auto_push(remote_name)))
    })?;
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
            unfinished,
        } = cli::run_blocking_sync(|| {
            // `unpack --force` may have put another store in this one's place.
            let _guard = store.lock()?;
            let config = store.read_config()?;
            ensure_same_remote(&config, remote_name, &remote)?;
            if let Some(id) = options.local_id {
                ensure_still_synced(store, &config, id)?;
            }
            apply(store, &pulled, options.asset_retry.as_ref())
        })?;
        on_applied(&report);
        drop(guard);
        if let Some(e) = unfinished {
            return Err(e);
        }
        options.asset_retry = report.asset_retry.clone();
        // A merge or fast-forward on an earlier attempt still happened.
        if let Some(earlier) = earlier.take() {
            if report.change == HeadChange::Unchanged {
                report.change = earlier.change;
            }
            report.discarded.splice(0..0, earlier.discarded);
            report.asset_conflict_count += earlier.asset_conflict_count;
        }
        let may_upload = match options.local_id {
            None => true,
            Some(_) => {
                cli::run_blocking_sync(|| consent::of(&remote.url, &remote.doc_id))?.may_upload()
            }
        };
        let already_pushed = report.author.is_some() && report.author == options.pushed_author;
        if !push || (contributors_only && already_pushed) {
            return Ok(report);
        }
        if !auto_push || !may_upload {
            // Contributors' names alone aren't worth telling the user about.
            report.unpushed = !auto_push && !contributors_only;
            report.held = auto_push && !contributors_only;
            report.author = None;
            return Ok(report);
        }
        let server_head = report.remote_head.clone();
        let may_push = || ensure_may_push(store, remote_name, &remote, options.local_id);
        let pushed =
            cli::push_from_server_head(store, remote_name, &remote, server_head, true, may_push);
        match pushed.await {
            Ok(pushed) => {
                report.pushed = !pushed.already_up_to_date;
                report.remote_head = Some(pushed.server_head);
                return Ok(report);
            }
            Err(e) if e.is::<cli::NotFastForward>() && attempt < MAX_ATTEMPTS => {
                earlier = Some(report);
            }
            Err(e) => return Err(e.context(PushFailed)),
        }
    }
    unreachable!("the last attempt returns")
}

/// The command that allows background sync of the document in `store`.
pub(crate) fn allow_command(store: &Store) -> String {
    let file = store.working_copy_path();
    let file = file.to_string_lossy();
    cli::verso_command(&["daemon", "allow"], &[&file], cfg!(windows))
}

fn ensure_same_remote(
    config: &verso_core::store::Config,
    remote_name: &str,
    remote: &verso_core::store::RemoteConfig,
) -> Result<()> {
    let now = config.remotes.get(remote_name);
    anyhow::ensure!(
        now.is_some_and(|now| (&now.url, &now.doc_id) == (&remote.url, &remote.doc_id)),
        "the remote was changed during the sync"
    );
    Ok(())
}

/// Fail if the user has excluded, archived, forgotten or relocated the document
/// `local_id` since the sync of `store` began.
fn ensure_still_synced(
    store: &Store,
    config: &verso_core::store::Config,
    local_id: &str,
) -> Result<()> {
    anyhow::ensure!(
        !crate::index::is_excluded(store, Some(config))?,
        "the document was excluded from syncing during the sync"
    );
    // By ID, as a forgotten document may have been listed again.
    let entry = crate::index::by_id(local_id)?.filter(|e| !e.archived);
    let entry = entry.context("the document was archived or forgotten during the sync")?;
    ensure_same_place(store, &entry)
}

/// Fail if the document `entry` was relocated away from `store`.
fn ensure_same_place(store: &Store, entry: &crate::index::IndexEntry) -> Result<()> {
    anyhow::ensure!(crate::index::is_at(entry, store)?, RELOCATED);
    Ok(())
}

const RELOCATED: &str = "the document was relocated during the sync";

/// Whether the document `local_id` has its files somewhere else than `store` by
/// now, so that a sync of `store` says nothing about it.
pub(crate) fn was_relocated(local_id: &str, store: &Store) -> bool {
    let entry = crate::index::by_id(local_id).ok().flatten();
    entry.is_some_and(|e| ensure_same_place(store, &e).is_err())
}

/// Fail if the user has changed their mind since the sync began. Called under
/// the lock that what is pushed is read under, so a commit made after opting
/// out is never sent.
pub(crate) fn ensure_may_push(
    store: &Store,
    remote_name: &str,
    remote: &verso_core::store::RemoteConfig,
    local_id: Option<&str>,
) -> Result<()> {
    let config = store.read_config()?;
    ensure_same_remote(&config, remote_name, remote)?;
    anyhow::ensure!(
        config.auto_push(remote_name),
        "auto_push was turned off during the sync"
    );
    if let Some(id) = local_id {
        ensure_still_synced(store, &config, id)?;
        anyhow::ensure!(
            consent::of(&remote.url, &remote.doc_id)?.may_upload(),
            "uploading was turned off during the sync"
        );
    }
    Ok(())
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
    let mut applied = apply_locked(store, pulled, asset_retry)?;
    match store.read_comments() {
        Ok(comments) => applied.report.comments_digest = compute_comments_digest(&comments),
        // `HEAD` may have moved, which the caller has to hear of.
        Err(e) => {
            applied.unfinished.get_or_insert(e);
        }
    }
    Ok(applied)
}

fn apply_locked(
    store: &Store,
    pulled: &Value,
    asset_retry: Option<&AssetRetry>,
) -> Result<Applied> {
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
    let own_id = own_author_id(store);
    let annotations = cli::accept_pulled_records(store, pulled, own_id.as_deref())?;
    let author = match config.author {
        Some(author) => {
            reconcile_author(store, &author.contributor(None))?;
            Some((author.name, author.email))
        }
        // The record isn't changed: the environment of a daemon may be older.
        None => {
            let mut known = store.read_contributors()?.into_iter();
            let own = known.find(|c| Some(&c.id) == own_id.as_ref());
            own.map(|c| (c.name, c.email))
        }
    };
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
        unpushed: false,
        held: false,
        comments_digest: String::new(),
        discarded: Vec::new(),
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
        return Ok(Applied {
            report,
            push: head.is_some(),
            contributors_only: false,
            unfinished: None,
        });
    };
    let behind = match &head {
        None => true,
        Some(h) if *h == remote_head || cli::is_ancestor(store, &remote_head, h)? => {
            // Nothing to bring into the text: the annotations' anchors can
            // be moved to HEAD even with uncommitted edits, which they
            // don't depend on.
            cli::append_merged_annotations(store, &annotations)?;
            reanchor(store, Some(h), h)?;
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
            discarded,
            asset_conflicts,
        } = merge;
        if (discarded.is_some() || asset_conflicts > 0) && !store.read_config()?.merge.auto_resolve
        {
            let mut overlaps = Vec::new();
            let whole_document = discarded.as_ref().is_some_and(|d| d.whole_document);
            if let Some(d) = discarded.filter(|_| !whole_document) {
                overlaps.push(format!("{} edit(s)", d.lww_count));
            }
            if asset_conflicts > 0 {
                overlaps.push(format!("{asset_conflicts} asset file(s)"));
            }
            let mut problems = Vec::new();
            if whole_document {
                problems.push(
                    "too many lines changed to combine this document with the remote's, so a \
                     merge would keep only the newer side's whole document"
                        .to_string(),
                );
            }
            if !overlaps.is_empty() {
                problems.push(format!("{} overlap the remote's", overlaps.join(" and ")));
            }
            let reason = format!(
                "{} and [merge] auto_resolve is off; run `{}` from the document's directory",
                problems.join("; "),
                merge_command(store, &["merge"], &remote_head)
            );
            return hold(store, report, &annotations, SyncState::Conflict, reason);
        }
        store.store_object(&revision.content_hash, canonical.as_bytes())?;
        store.store_revision(&revision)?;
        report.change = HeadChange::Merge;
        report.discarded = discarded.into_iter().collect();
        report.asset_conflict_count = asset_conflicts;
        (revision.rev_id, canonical)
    };

    // Before HEAD moves: if the file changed since it was read, it now has
    // edits of its own, and HEAD has to stay with them.
    match ops::replace_working_copy(store, seen.as_deref(), &text) {
        Ok(()) => {}
        Err(e) if ops::is_working_copy_changed(&e) => {
            report.change = HeadChange::Unchanged;
            report.discarded.clear();
            report.asset_conflict_count = 0;
            let reason = "the file changed during the sync".to_string();
            return hold(store, report, &annotations, SyncState::RemoteAhead, reason);
        }
        Err(e) => return Err(e),
    }
    store
        .write_head(&new_head)
        .map_err(|e| failed_before_head_moved(e, &report.discarded, store))?;
    restore_assets(store, head.as_deref(), &new_head, &mut report);
    report.head = Some(new_head.clone());
    let finished = cli::append_merged_annotations(store, &annotations)
        .and_then(|()| reanchor(store, head.as_deref(), &new_head))
        .and_then(|_| applied(store, report.clone(), &new_head, &remote_head, pulled));
    Ok(finished.unwrap_or_else(|e| Applied {
        report,
        push: false,
        contributors_only: false,
        unfinished: Some(e),
    }))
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

/// The ID of the contributor that a commit here would be recorded as, wherever
/// its name and email are set. Its record keeps the local ones when a remote's
/// records are saved. `None` if there is no author, and also if none can be
/// found out, as that must not stop a pull or a sync.
pub(crate) fn own_author_id(store: &Store) -> Option<String> {
    let found = serve::find_author(store).unwrap_or_else(|e| {
        let file = crate::terminal::printable_path(&store.working_copy_path());
        let problem = printable(&format!("{e:#}"));
        cli::warn_once(format!(
            "can't tell who the author of {file} is, so the remote may replace their name: {problem}"
        ));
        None
    });
    found.map(|(_, email, _)| verso_core::objects::compute_contributor_id(&email))
}

/// Bring the record of `own`, the contributor of `[author]` in the config, up
/// to it: the name may have been edited since the last commit. After an edit of
/// the email, `own` is another contributor (spec §5.1.1), and the old one's
/// record stays as it is. No record is added: one that has written nothing here
/// isn't published.
fn reconcile_author(store: &Store, own: &verso_core::objects::Contributor) -> Result<()> {
    let contributors = store.read_contributors()?;
    let Some(known) = contributors.iter().find(|c| c.id == own.id) else {
        return Ok(());
    };
    if known.name != own.name || known.email != own.email {
        store.append_contributor(&verso_core::objects::Contributor {
            agent: known.agent.clone(),
            ..own.clone()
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
            printable(&changed.join(", "))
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
        unfinished: None,
    })
}

/// Move the comments' and suggestions' anchors to `head`, through the revisions since
/// `old_head` (protocol §2.2). The records are already saved, so a failure only warns.
fn reanchor(store: &Store, old_head: Option<&str>, head: &str) -> Result<()> {
    let result = (|| -> Result<()> {
        let rev = store.read_revision(head)?;
        let text = String::from_utf8(store.read_object(&rev.content_hash)?)
            .context("HEAD's text is not valid UTF-8")?;
        cli::reanchor_comments(store, old_head, (head, &text), true)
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
        unfinished: None,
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
                && r["agent"].as_str().filter(|a| cli::is_valid_agent(a)) == c.agent.as_deref()
        })
    };
    Ok(!cli::contributors_to_send(store)?.iter().all(known))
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

/// Everything local that decides whether a document needs a sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalState {
    pub(crate) head: Option<String>,
    pub(crate) comments_digest: String,
    pub(crate) target: SyncTarget,
    /// Whether the file has no uncommitted edits. Asset files aren't looked
    /// at.
    is_clean: bool,
    auto_resolve: bool,
    /// The name and email of `[author]` in the config.
    author: Option<(String, String)>,
    /// What the daemon may do with `target`.
    pub(crate) consent: Consent,
}

/// The remote a document syncs with, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SyncTarget {
    pub(crate) name: String,
    pub(crate) url: String,
    pub(crate) doc_id: String,
    pub(crate) auto_push: bool,
}

impl SyncTarget {
    /// [`Self::of`], for the document at `path`.
    pub(crate) fn at(path: &std::path::Path) -> Option<Self> {
        Self::of(&Store::open_for_file(path).ok()?.read_config().ok()?)
    }

    /// From a document's config. `None` without a remote that has a document.
    pub(crate) fn of(config: &verso_core::store::Config) -> Option<Self> {
        let (name, url, doc_id) = serve::default_remote(config)?;
        let auto_push = config.auto_push(&name);
        Some(SyncTarget {
            name,
            url,
            doc_id,
            auto_push,
        })
        .filter(|t| !t.doc_id.is_empty())
    }
}

impl LocalState {
    /// [`Self::read`], but giving up soon when another process holds the
    /// store's lock ([`crate::catalog::is_held`]).
    pub(crate) fn read_briefly(store: &Store) -> Result<Option<Self>> {
        let _guard = crate::catalog::lock_briefly(store)?;
        Self::read(store)
    }

    /// Read it from `store`. `None` if there is nothing to sync with.
    pub(crate) fn read(store: &Store) -> Result<Option<Self>> {
        let _guard = store.read_lock()?;
        let config = store.read_config()?;
        let Some(target) = SyncTarget::of(&config) else {
            return Ok(None);
        };
        let head = store.read_head()?;
        let text = store.read_working_copy_if_exists()?;
        let is_clean = match (&head, text) {
            (_, None) => false,
            (None, Some(text)) => text.is_empty(),
            (Some(head), Some(text)) => {
                canon::content_hash(&canon::canonicalize(&text))
                    == store.read_revision(head)?.content_hash
            }
        };
        Ok(Some(LocalState {
            head,
            comments_digest: compute_comments_digest(&store.read_comments()?),
            consent: consent::of(&target.url, &target.doc_id)?,
            target,
            is_clean,
            auto_resolve: config.merge.auto_resolve,
            author: config.author.map(|a| (a.name, a.email)),
        }))
    }

    /// Whether what gets pushed, and where to, is the same as in `other`.
    pub(crate) fn has_same_commits(&self, other: &Self) -> bool {
        (
            &self.head,
            &self.comments_digest,
            &self.target,
            &self.author,
        ) == (
            &other.head,
            &other.comments_digest,
            &other.target,
            &other.author,
        )
    }
}

/// What `documentSyncStates` says about a document (protocol §4.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteState {
    pub(crate) head: Option<String>,
    pub(crate) comments_digest: String,
}

/// The last sync of a document, as the daemon remembers it.
#[derive(Debug, Clone)]
pub(crate) struct LastSync {
    pub(crate) report: SyncReport,
    pub(crate) at: String,
    /// The document as the sync left it. A commit made during the sync isn't
    /// in it.
    local: LocalState,
    /// The remote as it was just before, if it was asked.
    remote: Option<RemoteState>,
}

impl RemoteState {
    /// Whether the remote has the same revision, comments and suggestions.
    pub(crate) fn matches(&self, local: &LocalState) -> bool {
        self.head == local.head && self.comments_digest == local.comments_digest
    }
}

impl LastSync {
    /// Whether the document changed in a way that calls for another sync.
    pub(crate) fn is_outdated(&self, local: &LocalState) -> bool {
        // A sync that was held back may work once the file is clean, or the
        // config lets it merge.
        !self.local.has_same_commits(local)
            || (self.is_held_back() && self.local != *local)
            || (self.report.held && local.consent.may_upload())
    }

    /// The document as the sync left it.
    pub(crate) fn local(&self) -> &LocalState {
        &self.local
    }

    /// Whether the remote has something that couldn't be brought in.
    pub(crate) fn is_held_back(&self) -> bool {
        self.report.state != SyncState::Synced
    }
}

/// Whether a document needs a sync, given what its remote has.
pub(crate) fn needs_sync(
    local: &LocalState,
    remote: &RemoteState,
    last: Option<&LastSync>,
) -> bool {
    if last.is_some_and(|l| l.report.asset_retry.is_some()) {
        return true;
    }
    if remote.matches(local) {
        // A new name of the author's is pushed too, but the digest doesn't
        // cover it.
        return last.is_some_and(|l| l.local.author != local.author);
    }
    // They can stay different: uncommitted edits, a conflict, or
    // `auto_push = false`. Trying again only helps once something changes.
    !last.is_some_and(|l| l.remote.as_ref() == Some(remote) && !l.is_outdated(local))
}

/// How the daemon runs one sync.
#[derive(Default)]
pub(crate) struct SyncRequest<'a> {
    /// See [`SyncOptions::write_lock`].
    pub(crate) write_lock: Option<&'a tokio::sync::Mutex<()>>,
    /// See [`sync_document_with`].
    pub(crate) on_applied: Option<&'a (dyn Fn(&SyncReport) + Sync)>,
    /// Nobody asked for it (see [`SyncOptions::pushed_author`]).
    pub(crate) is_background: bool,
    /// The remote's state that made it necessary, if known.
    pub(crate) remote: Option<RemoteState>,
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

    /// Wait for the document `id`'s turn. Hold the result during
    /// [`Self::sync`].
    pub(crate) async fn turn(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let slot = {
            let mut running = self.running.lock().unwrap();
            running.entry(id.to_string()).or_default().clone()
        };
        slot.lock_owned().await
    }

    /// Sync the document `id`, whose store is `store`, with its default
    /// remote (see [`serve::default_remote`]).
    pub(crate) async fn sync(
        &self,
        id: &str,
        store: &Store,
        request: SyncRequest<'_>,
    ) -> Result<LastSync> {
        let config = cli::run_blocking_sync(|| store.read_config())?;
        let (name, _, _) = serve::default_remote(&config).context(
            "the document has no remote (run `verso share` or `verso remote add` first)",
        )?;
        let last = self.last(id);
        let is_pushed = |l: &LastSync| l.report.state == SyncState::Synced;
        let options = SyncOptions {
            asset_retry: last.as_ref().and_then(|l| l.report.asset_retry.clone()),
            pushed_author: last
                .filter(|l| request.is_background && is_pushed(l))
                .and_then(|l| l.report.author),
            write_lock: request.write_lock,
            local_id: Some(id),
        };
        // Before the sync, so a change during it counts as one after it.
        // `None` without a document ID, which the sync itself reports.
        let before = cli::run_blocking_sync(|| LocalState::read(store))?;
        let mut discarded = Vec::new();
        let result = sync_document_with(store, &name, options, |report| {
            discarded.extend(report.discarded.iter().cloned());
            if let Some(on_applied) = request.on_applied {
                on_applied(report);
            }
        })
        .await;
        // `on_applied` is what logs it for a background sync.
        if request.is_background {
            discarded.clear();
        }
        let report = result.map_err(|e| failed_after_merge(e, &discarded, store))?;
        // What the sync found isn't about the files the document has now.
        anyhow::ensure!(
            !cli::run_blocking_sync(|| was_relocated(id, store)),
            RELOCATED
        );
        let before = before.context("the remote was changed during the sync")?;
        let synced = LastSync {
            local: LocalState {
                head: report.head.clone(),
                comments_digest: report.comments_digest.clone(),
                ..before
            },
            remote: request.remote,
            at: crate::time::now_iso8601(),
            report,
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
