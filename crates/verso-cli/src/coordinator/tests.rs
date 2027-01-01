//! Tests of [`super`] against the in-process remote of [`crate::sync::tests`].

use super::*;
use crate::consent;
use crate::serve::ARRIVES;
use crate::sync::tests::{
    clone, comment, commit, contributor, register, serve_remote, Failure, Remote, BASE,
};

const TIMING: Timing = Timing {
    poll: Duration::from_millis(200),
    sweep: Duration::from_secs(3600),
    debounce: Duration::from_millis(20),
    reconnect: (Duration::from_millis(50), Duration::from_millis(200)),
};
/// Longer than several polls.
const A_WHILE: Duration = Duration::from_millis(1200);
/// When nothing has happened for this long, no more is expected.
const QUIET: Duration = Duration::from_secs(3);

/// A document in the index, whose remote has the same revision.
struct Shared {
    tmp: tempfile::TempDir,
    store: Store,
    remote: Remote,
    id: String,
}

impl Shared {
    async fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let first = Store::init(tmp.path(), "first").unwrap();
        commit(&first, &contributor("Ann"), BASE);
        let store = clone(&first, tmp.path(), "local");
        let server = clone(&first, tmp.path(), "server");
        let remote = serve_remote(server, &[&store]).await;
        let id = register(&store);
        Shared {
            tmp,
            store,
            remote,
            id,
        }
    }

    /// A registry that sees only this test's documents.
    fn registry(&self) -> Arc<DocRegistry> {
        DocRegistry::daemon_under(self.tmp.path())
    }

    fn set_auto_push(&self, on: bool) {
        let mut config = self.store.read_config().unwrap();
        config.sync.auto_push = Some(on);
        self.store.write_config(&config).unwrap();
    }

    fn commit(&self, text: &str) -> String {
        let head = commit(&self.store, &contributor("Ann"), text);
        // As every command that writes does.
        register(&self.store);
        head
    }

    fn comment_on_remote(&self, id: &str) {
        let store = self.remote.store();
        let head = self.remote.head();
        let record = comment(id, &head, &contributor("Ann"));
        store.append_comment(&record.to_string()).unwrap();
        self.remote.announce();
    }

    fn has_comment(&self, id: &str) -> bool {
        let records = self.store.read_comments().unwrap();
        records.iter().any(|r| r["id"] == id)
    }

    fn is_current(&self) -> bool {
        self.store.read_head().unwrap() == Some(self.remote.head())
    }
}

fn start(doc: &Shared, max_active: usize, timing: Timing) -> Arc<Coordinator> {
    let registry = doc.registry();
    let catalog = Catalog::new(registry.clone());
    catalog.set_max_active(max_active);
    let coordinator = Arc::new(Coordinator::new(catalog.clone(), registry, timing));
    catalog.start();
    coordinator.start();
    coordinator
}

async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + ARRIVES;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Wait until `count` has stayed the same for [`QUIET`], and return it. Fails
/// if it never does, as when each change leads to another. Doesn't notice
/// tries that are further and further apart, as after failures.
async fn settled<T: PartialEq + std::fmt::Debug>(what: &str, mut count: impl FnMut() -> T) -> T {
    let deadline = Instant::now() + ARRIVES;
    let mut last = count();
    loop {
        tokio::time::sleep(QUIET).await;
        let now = count();
        if now == last {
            return now;
        }
        assert!(Instant::now() < deadline, "{what} never settled: {now:?}");
        last = now;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_active_document_syncs_both_ways_by_itself() {
    let doc = Shared::new().await;
    let _coordinator = start(&doc, 50, TIMING);
    wait_for("the socket", || doc.remote.sockets() > 0).await;

    let head = doc.commit(&BASE.replace("Third", "3rd"));
    wait_for("the push", || doc.remote.head() == head).await;
    doc.comment_on_remote("c1");
    wait_for("the comment", || doc.has_comment("c1")).await;

    // Neither side's news of a sync starts another.
    settled("syncing", || (doc.remote.pulls(), doc.remote.pushes())).await;
    assert_eq!(doc.remote.pushes(), 1);
}

/// Also when no sync was needed to find out, which leaves `sync_state` empty.
#[tokio::test(flavor = "multi_thread")]
async fn a_summary_says_whether_the_remote_is_the_same() {
    let doc = Shared::new().await;
    let coordinator = start(&doc, 50, TIMING);
    let has = |what: &str| {
        let summary = coordinator.catalog.summary(&doc.id);
        format!("{summary:?}").contains(what)
    };
    wait_for("the check", || has("matches_remote: true")).await;
    assert!(has("sync_state: None"));

    doc.set_auto_push(false);
    doc.commit(&BASE.replace("Third", "3rd"));
    // The new config alone can start a sync, which has nothing to push. Wait
    // for the one that saw the commit, and until the catalog has its outcome.
    wait_for("the sync of the commit", || {
        let last = coordinator.last(&doc.id);
        last.is_some_and(|l| l.report.unpushed) && has("syncing: false")
    })
    .await;
    assert!(has("sync_state: Some(Synced)"));
    assert!(has("matches_remote: false"));

    // Still so after a check that finds nothing to do.
    let checks = doc.remote.checks();
    doc.remote.announce();
    wait_for("another check", || doc.remote.checks() > checks).await;
    tokio::time::sleep(A_WHILE).await;
    assert!(has("matches_remote: false"));

    doc.set_auto_push(true);
    register(&doc.store);
    wait_for("the push", || has("matches_remote: true")).await;

    // A check that began before that sync ended knows less.
    let catalog = &coordinator.catalog;
    let begun = Instant::now();
    let target = coordinator.last(&doc.id).unwrap().local().target.clone();
    let matched = || Some(Matched::of(coordinator.last(&doc.id).unwrap().local()));
    catalog.synced(&doc.id, SyncState::Synced, None, None);
    catalog.remote_checked(&doc.id, begun, &target, Ok(matched()));
    assert!(has("matches_remote: false"));
    catalog.remote_checked(&doc.id, Instant::now(), &target, Ok(matched()));
    assert!(has("matches_remote: true"));

    // What is known of one remote says nothing about another.
    let real = doc.store.read_config().unwrap();
    let mut config = real.clone();
    config.remotes.get_mut("origin").unwrap().doc_id = "another00000".into();
    doc.store.write_config(&config).unwrap();
    catalog.refresh().unwrap();
    assert!(has("matches_remote: false"));
    // Nor does a check of the old one that ends only now.
    catalog.remote_checked(&doc.id, Instant::now(), &target, Ok(matched()));
    assert!(has("matches_remote: false"));
    let late = Err("too late".to_string());
    catalog.remote_checked(&doc.id, Instant::now(), &target, late);
    assert!(!has("too late"));
}

/// A Cold document is only synced by a sweep, but isn't called the same until
/// then.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_cold_document_no_longer_matches_its_remote() {
    let doc = Shared::new().await;
    let coordinator = start(&doc, 0, TIMING);
    let matches = || {
        coordinator.catalog.refresh().unwrap();
        let summary = coordinator.catalog.summary(&doc.id);
        format!("{summary:?}").contains("matches_remote: true")
    };
    wait_for("the check", matches).await;

    let record = comment("c1", &doc.remote.head(), &contributor("Ann"));
    doc.store.append_comment(&record.to_string()).unwrap();
    wait_for("the comment to be noticed", || !matches()).await;
    std::fs::write(doc.store.verso_dir().join("comments.jsonl"), "").unwrap();
    wait_for("the comment to be gone", matches).await;

    commit(
        &doc.store,
        &contributor("Ann"),
        &BASE.replace("Third", "3rd"),
    );
    wait_for("the commit to be noticed", || !matches()).await;
    assert_eq!(doc.remote.pushes(), 0);
}

/// Not through the index: `git checkout`, or `verso serve`.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_that_no_command_records_is_noticed() {
    let doc = Shared::new().await;
    let slow = Timing {
        poll: Duration::from_secs(600),
        ..TIMING
    };
    let coordinator = start(&doc, 50, slow);
    wait_for("the socket", || doc.remote.sockets() > 0).await;
    wait_for("the check", || {
        doc.remote.checks() > 0 && coordinator.followed_count() == 1
    })
    .await;
    let text = BASE.replace("Third", "3rd");
    let head = commit(&doc.store, &contributor("Ann"), &text);
    wait_for("the push", || doc.remote.head() == head).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_without_sockets_is_polled() {
    let mut doc = Shared::new().await;
    doc.remote = doc.remote.without_sockets();
    let _coordinator = start(&doc, 50, TIMING);
    wait_for("a poll", || doc.remote.checks() > 2).await;
    assert_eq!(doc.remote.pulls(), 0, "nothing differs");
    doc.comment_on_remote("c1");
    wait_for("the comment", || doc.has_comment("c1")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sweep_finds_remote_comments_on_cold_documents() {
    let doc = Shared::new().await;
    let sweeping = Timing {
        sweep: Duration::from_millis(500),
        ..TIMING
    };
    let coordinator = start(&doc, 0, sweeping);
    wait_for("a sweep", || doc.remote.checks() > 0).await;
    doc.comment_on_remote("c1");
    wait_for("the comment", || {
        let summary = coordinator.catalog.summary(&doc.id).unwrap();
        assert!(!summary.is_active());
        format!("{summary:?}").contains("unresolved_comment_count: Some(1)")
    })
    .await;
    assert_eq!(doc.remote.sockets(), 0);
    assert_eq!(coordinator.followed_count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_excluded_document_never_syncs() {
    let doc = Shared::new().await;
    index::set_excluded(&doc.id, true).unwrap();
    let sweeping = Timing {
        sweep: Duration::from_millis(200),
        ..TIMING
    };
    let coordinator = start(&doc, 50, sweeping);
    let head = doc.commit(&BASE.replace("Third", "3rd"));
    doc.comment_on_remote("c1");
    wait_for("the index", || {
        coordinator.catalog.summary(&doc.id).is_some()
    })
    .await;
    coordinator.sync_all();
    let error = coordinator.sync_now(&doc.id).await.unwrap_err();
    assert!(error.to_string().contains("excluded"), "{error}");
    tokio::time::sleep(A_WHILE).await;
    let asked = (doc.remote.checks(), doc.remote.pulls(), doc.remote.pushes());
    assert_eq!(asked, (0, 0, 0));

    index::set_excluded(&doc.id, false).unwrap();
    wait_for("the push", || doc.remote.head() == head).await;
    assert!(doc.has_comment("c1"));

    index::set_excluded(&doc.id, true).unwrap();
    wait_for("the socket to close", || {
        coordinator.followed_count() == 0 && doc.remote.sockets() == 0
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_archived_document_stops_syncing_until_it_is_back() {
    let doc = Shared::new().await;
    let coordinator = start(&doc, 50, TIMING);
    wait_for("the socket", || doc.remote.sockets() > 0).await;
    index::set_archived(&doc.id, true).unwrap();
    wait_for("the socket to close", || {
        coordinator.followed_count() == 0 && doc.remote.sockets() == 0
    })
    .await;
    let before = (doc.remote.pulls(), doc.remote.pushes());
    let head = doc.commit(&BASE.replace("Third", "3rd"));
    coordinator.sync_all();
    let error = coordinator.sync_now(&doc.id).await.unwrap_err();
    assert!(error.to_string().contains("archived"), "{error}");
    tokio::time::sleep(A_WHILE).await;
    assert_eq!((doc.remote.pulls(), doc.remote.pushes()), before);

    index::set_archived(&doc.id, false).unwrap();
    wait_for("the push", || doc.remote.head() == head).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_sync_stops_once_the_document_is_archived_or_forgotten() {
    let doc = Shared::new().await;
    let config = doc.store.read_config().unwrap();
    let origin = &config.remotes["origin"];
    let may_push = |id: &str| crate::sync::ensure_may_push(&doc.store, "origin", origin, Some(id));
    may_push(&doc.id).unwrap();
    index::set_archived(&doc.id, true).unwrap();
    let error = may_push(&doc.id).unwrap_err().to_string();
    assert!(error.contains("archived"), "{error}");
    index::set_archived(&doc.id, false).unwrap();
    may_push(&doc.id).unwrap();

    index::forget(&doc.id).unwrap();
    let error = may_push(&doc.id).unwrap_err().to_string();
    assert!(error.contains("forgotten"), "{error}");
    // Listed again, it is another one.
    let new = register(&doc.store);
    may_push(&new).unwrap();
    assert!(may_push(&doc.id).is_err());
}

/// It keeps its ID, but a sync of the old files says nothing about the new ones.
#[tokio::test(flavor = "multi_thread")]
async fn a_document_relocated_during_a_sync_is_synced_where_it_is_now() {
    let doc = Shared::new().await;
    let new = clone(&doc.store, doc.tmp.path(), "relocated");
    new.write_config(&doc.store.read_config().unwrap()).unwrap();
    let coordinator = start(&doc, 50, TIMING);
    wait_for("the socket", || doc.remote.sockets() > 0).await;
    let runtime = coordinator.registry.get(&doc.id).unwrap();
    let lock = runtime.write_lock();
    let held = lock.lock().await;
    let pulls = doc.remote.pulls();
    crate::sync::tests::push_from_elsewhere(&doc.remote, &BASE.replace("Third", "3rd"));
    doc.remote.announce();
    // It has fetched, and waits to apply that.
    wait_for("the fetch", || doc.remote.pulls() > pulls).await;
    let old_head = doc.store.read_head().unwrap();
    std::fs::remove_file(doc.store.working_copy_path()).unwrap();
    index::relocate(&doc.id, &new.working_copy_path(), false).unwrap();
    drop(held);

    wait_for("the sync of the new files", || {
        new.read_head().unwrap() == Some(doc.remote.head())
    })
    .await;
    assert_eq!(doc.store.read_head().unwrap(), old_head);
    assert!(coordinator.failures.lock().unwrap().is_empty());
    wait_for("the outcome", || {
        let summary = format!("{:?}", coordinator.catalog.summary(&doc.id));
        assert!(!summary.contains("relocated during"), "{summary}");
        summary.contains("sync_state: Some(Synced)")
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_push_off_keeps_commits_local_but_brings_in_the_remotes() {
    let doc = Shared::new().await;
    doc.set_auto_push(false);
    let coordinator = start(&doc, 50, TIMING);
    wait_for("the socket", || doc.remote.sockets() > 0).await;
    let head = doc.commit(&BASE.replace("Third", "3rd"));
    wait_for("the sync", || {
        coordinator.last(&doc.id).is_some_and(|l| l.report.unpushed)
    })
    .await;
    doc.comment_on_remote("c1");
    wait_for("the comment", || doc.has_comment("c1")).await;
    // Asked for, it still doesn't push.
    let last = coordinator.sync_now(&doc.id).await.unwrap();
    assert!(last.report.unpushed && !last.report.pushed);

    // The two sides differ for good, which isn't pulled over and over, once
    // it is known what the remote had at the last sync.
    let mut before = 0;
    for _ in 0..2 {
        before = doc.remote.pulls();
        let checks = doc.remote.checks();
        doc.remote.announce();
        wait_for("a check", || doc.remote.checks() > checks).await;
        settled("pulling", || doc.remote.pulls()).await;
    }
    assert_eq!(doc.remote.pulls(), before);
    assert_eq!(doc.remote.pushes(), 0);

    doc.set_auto_push(true);
    register(&doc.store);
    wait_for("the push", || doc.remote.head() == head).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_file_is_let_go_and_picked_up_again() {
    let doc = Shared::new().await;
    let coordinator = start(&doc, 50, TIMING);
    wait_for("the socket", || doc.remote.sockets() > 0).await;
    let text = std::fs::read_to_string(doc.store.working_copy_path()).unwrap();
    std::fs::remove_file(doc.store.working_copy_path()).unwrap();
    wait_for("the document to be let go", || {
        coordinator.followed_count() == 0 && doc.remote.sockets() == 0
    })
    .await;
    doc.comment_on_remote("c1");
    settled("asking", || (doc.remote.checks(), doc.remote.pulls())).await;
    let has_failures = || !coordinator.failures.lock().unwrap().is_empty();
    wait_for("failures to be dropped", || !has_failures()).await;

    std::fs::write(doc.store.working_copy_path(), text).unwrap();
    register(&doc.store);
    wait_for("the comment", || doc.has_comment("c1")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_sync_is_tried_again_less_and_less_often() {
    let doc = Shared::new().await;
    doc.remote.refuse_pushes(Some("the disk is full"));
    let coordinator = start(&doc, 50, TIMING);
    wait_for("the socket", || doc.remote.sockets() > 0).await;
    let head = doc.commit(&BASE.replace("Third", "3rd"));
    wait_for("three tries", || doc.remote.pushes() >= 3).await;
    let summary = format!("{:?}", coordinator.catalog.summary(&doc.id).unwrap());
    assert!(summary.contains("the disk is full"), "{summary}");
    // By now it waits at least two polls between tries.
    let (before, started) = (doc.remote.pushes(), Instant::now());
    tokio::time::sleep(A_WHILE).await;
    let tries = (doc.remote.pushes() - before) as u128;
    let polls = started.elapsed().as_millis() / TIMING.poll.as_millis();
    assert!(
        tries <= polls / 2 + 1,
        "{tries} more tries in {polls} polls"
    );

    doc.remote.refuse_pushes(None);
    wait_for("the push", || doc.remote.head() == head).await;
    wait_for("the error to clear", || {
        let summary = coordinator.catalog.summary(&doc.id).unwrap();
        format!("{summary:?}").contains("sync_error: None")
    })
    .await;
    let has_failures = || !coordinator.failures.lock().unwrap().is_empty();
    wait_for("the failure to be dropped", || !has_failures()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_remote_is_reported_and_caught_up_with() {
    let doc = Shared::new().await;
    let real = doc.store.read_config().unwrap();
    let mut config = real.clone();
    config.remotes.get_mut("origin").unwrap().url = "http://127.0.0.1:1".into();
    doc.store.write_config(&config).unwrap();
    consent::decide(&[("http://127.0.0.1:1", &doc.origin().1)], true).unwrap();
    let coordinator = start(&doc, 50, TIMING);
    wait_for("the error", || {
        let summary = coordinator.catalog.summary(&doc.id);
        format!("{summary:?}").contains("failed to reach server")
    })
    .await;
    // The new remote is picked up as soon as the config changes.
    doc.store.write_config(&real).unwrap();
    let head = doc.commit(&BASE.replace("Third", "3rd"));
    wait_for("the push", || doc.remote.head() == head).await;
    wait_for("the socket", || doc.remote.sockets() > 0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_held_back_by_edits_are_merged_after_a_commit() {
    let doc = Shared::new().await;
    let coordinator = start(&doc, 50, TIMING);
    wait_for("the socket", || doc.remote.sockets() > 0).await;
    let edited = BASE.replace("Third", "3rd");
    std::fs::write(doc.store.working_copy_path(), &edited).unwrap();
    let server = doc.remote.store();
    commit(&server, &contributor("Bob"), &BASE.replace("First", "1st"));
    doc.remote.announce();
    wait_for("the sync", || {
        let last = coordinator.last(&doc.id);
        last.is_some_and(|l| l.report.state == SyncState::RemoteAhead)
    })
    .await;
    assert_eq!(doc.store.read_working_copy().unwrap(), edited);
    wait_for("the reason", || {
        let summary = coordinator.catalog.summary(&doc.id);
        format!("{summary:?}").contains("commit them to merge")
    })
    .await;
    // There is nothing to try again for. Two more are fine, for the edit and
    // the news that may still have been on their way.
    let before = doc.remote.pulls();
    let pulls = settled("pulling", || doc.remote.pulls()).await;
    assert!(pulls <= before + 2, "{} more pulls", pulls - before);

    doc.commit(&edited);
    wait_for("the merge", || doc.is_current()).await;
    let merged = edited.replace("First", "1st");
    assert_eq!(doc.store.read_working_copy().unwrap(), merged);
}

/// Nothing of a push refused as not a fast-forward has arrived (protocol
/// §3.2). Its comment is sent again, even when edits hold back the merge.
#[tokio::test(flavor = "multi_thread")]
async fn a_comment_whose_push_lost_a_race_is_sent_after_the_merge() {
    let doc = Shared::new().await;
    let edited = BASE.replace("Third", "3rd");
    std::fs::write(doc.store.working_copy_path(), &edited).unwrap();
    doc.remote.before_next_push(|server| {
        commit(server, &contributor("Bob"), &BASE.replace("First", "1st"));
    });
    let coordinator = start(&doc, 50, TIMING);
    wait_for("the socket", || doc.remote.sockets() > 0).await;

    let ann = contributor("Ann");
    let note = comment("c1", &doc.remote.head(), &ann).to_string();
    doc.store.append_comment(&note).unwrap();
    register(&doc.store);
    wait_for("the sync", || {
        let last = coordinator.last(&doc.id);
        last.is_some_and(|l| l.report.state == SyncState::RemoteAhead)
    })
    .await;
    assert_eq!(doc.remote.pushes(), 1);
    let on_remote = || doc.remote.store().read_comments().unwrap();
    assert!(on_remote().is_empty());

    doc.commit(&edited);
    wait_for("the merge", || doc.is_current()).await;
    let [record] = &on_remote()[..] else {
        panic!("{:?}", on_remote());
    };
    assert_eq!(record["id"], "c1");
}

/// A push that failed may still have been stored (protocol §3.2). The daemon
/// finds that out by asking, without pushing again.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_that_was_stored_though_it_failed_is_not_repeated() {
    let doc = Shared::new().await;
    let coordinator = start(&doc, 50, TIMING);
    wait_for("the socket", || doc.remote.sockets() > 0).await;
    doc.remote.fail_next_push(Failure::Stored);
    let head = doc.commit(&BASE.replace("Third", "3rd"));
    wait_for("the push", || doc.remote.head() == head).await;

    settled("syncing", || (doc.remote.checks(), doc.remote.pushes())).await;
    assert_eq!(doc.remote.pushes(), 1);
    let summary = format!("{:?}", coordinator.catalog.summary(&doc.id).unwrap());
    assert!(summary.contains("sync_error: None"), "{summary}");
    assert!(coordinator.failures.lock().unwrap().is_empty());
}

/// A document whose sync has just failed, for calling `check_batch` by hand.
struct Failed {
    doc: Shared,
    coordinator: Arc<Coordinator>,
    docs: Vec<(String, LocalState)>,
}

impl Failed {
    /// With `is_missing`, the server doesn't have the document.
    async fn new(is_missing: bool) -> Self {
        let doc = Shared::new().await;
        let mut local = read_local(&doc.store).unwrap().unwrap();
        if is_missing {
            local.target.doc_id = "another00000".into();
            let mut config = doc.store.read_config().unwrap();
            config.remotes.get_mut("origin").unwrap().doc_id = local.target.doc_id.clone();
            doc.store.write_config(&config).unwrap();
        }
        let registry = doc.registry();
        let catalog = Catalog::new(registry.clone());
        let coordinator = Arc::new(Coordinator::new(catalog.clone(), registry, TIMING));
        catalog.refresh().unwrap();
        let docs = vec![(doc.id.clone(), local)];
        let failed = Failed {
            doc,
            coordinator,
            docs,
        };
        failed.fail();
        failed
    }

    fn fail(&self) {
        let (id, local) = &self.docs[0];
        let error = "internal error".to_string();
        self.coordinator.catalog.sync_failed(id, error);
        self.coordinator.note_failure(id, Some(local.clone()), None);
    }

    async fn check(&self, since: Instant) {
        let server = &self.docs[0].1.target.url;
        let coordinator = &self.coordinator;
        let missing = coordinator.check_batch(server, &self.docs, since, false);
        if let Some(missing) = missing.await {
            missing.await.unwrap();
        }
    }

    fn shows_failure(&self) -> bool {
        let summary = self.coordinator.catalog.summary(&self.doc.id).unwrap();
        format!("{summary:?}").contains("internal error")
    }

    fn has_retry(&self) -> bool {
        let failures = self.coordinator.failures.lock().unwrap();
        failures.contains_key(&self.doc.id)
    }
}

/// As above, when a check began before the push failed, and is answered after.
/// That is too old to clear the error, so the daemon has to ask again.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_from_before_a_failure_does_not_cancel_the_retry() {
    for is_missing in [false, true] {
        let begun = Instant::now();
        let failed = Failed::new(is_missing).await;
        failed.check(begun).await;
        assert!(failed.shows_failure() && failed.has_retry());

        failed.check(Instant::now()).await;
        assert!(!failed.shows_failure() && !failed.has_retry());
    }
}

/// Between clearing the error and dropping the retry, a newer sync could fail
/// and lose its retry. So a check does neither without the lock on retries.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_clears_the_error_only_together_with_the_retry() {
    for is_missing in [false, true] {
        let failed = Arc::new(Failed::new(is_missing).await);
        let check = {
            let _retries = failed.coordinator.failures.lock().unwrap();
            let checks = failed.doc.remote.checks();
            let checked = failed.clone();
            let check = tokio::spawn(async move { checked.check(Instant::now()).await });
            let deadline = Instant::now() + ARRIVES;
            while failed.doc.remote.checks() == checks {
                assert!(Instant::now() < deadline, "the remote wasn't asked");
                std::thread::sleep(Duration::from_millis(10));
            }
            // Time for the answer to arrive.
            std::thread::sleep(Duration::from_millis(300));
            assert!(failed.shows_failure(), "cleared without the lock");
            check
        };
        check.await.unwrap();
        assert!(!failed.shows_failure() && !failed.has_retry());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_document_is_not_read_over_and_over() {
    let doc = Shared::new().await;
    let log = doc.store.verso_dir().join("comments.jsonl");
    std::fs::write(&log, "not JSON\n").unwrap();
    let coordinator = start(&doc, 50, TIMING);
    wait_for("the document", || coordinator.followed_count() == 1).await;
    // On macOS, each change to what is watched is one of these.
    let mut events = coordinator.registry.watcher().subscribe();
    let mut rescans = 0;
    let rescans = settled("watching", || {
        while let Ok(event) = events.try_recv() {
            rescans += usize::from(event.need_rescan());
        }
        rescans
    })
    .await;
    // The first look at the document may still have been going on.
    assert!(rescans <= 2, "{rescans} rescans");

    std::fs::write(&log, "").unwrap();
    let head = doc.commit(&BASE.replace("Third", "3rd"));
    wait_for("the push", || doc.remote.head() == head).await;
    wait_for("the socket", || doc.remote.sockets() > 0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_document_locked_at_first_is_followed_once_it_can_be_read() {
    let doc = Shared::new().await;
    let lock = std::fs::File::create(doc.store.lock_path()).unwrap();
    lock.lock().unwrap();
    let coordinator = start(&doc, 50, TIMING);
    wait_for("the document", || coordinator.followed_count() == 1).await;
    assert_eq!(doc.remote.sockets(), 0);
    drop(lock);
    wait_for("the socket", || doc.remote.sockets() > 0).await;
}

#[test]
fn errors_are_shown_in_one_short_line() {
    let error = anyhow::anyhow!("a\n\u{1b}[31m{}", "é".repeat(1000));
    let text = describe(&error);
    assert!(text.starts_with("a  [31mé"), "{text}");
    assert_eq!(text.chars().count(), MAX_ERROR + 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_made_after_excluding_during_a_sync_is_not_pushed() {
    let doc = Shared::new().await;
    let before = doc.remote.head();
    doc.commit(&BASE.replace("Third", "3rd"));
    let exclude = |_: &crate::sync::SyncReport| {
        index::set_excluded(&doc.id, true).unwrap();
        doc.commit(&BASE.replace("Third", "Private"));
    };
    // Called between the fetch and the push.
    let request = SyncRequest {
        on_applied: Some(&exclude),
        ..Default::default()
    };
    let result = Syncer::default().sync(&doc.id, &doc.store, request).await;
    let err = format!("{:#}", result.unwrap_err());
    assert!(err.contains("excluded"), "{err}");
    assert_eq!((doc.remote.pushes(), doc.remote.head()), (0, before));
}

#[tokio::test(flavor = "multi_thread")]
async fn sweeps_do_not_retry_a_failing_sync_early() {
    let doc = Shared::new().await;
    doc.remote.refuse_pushes(Some("the disk is full"));
    // The first retry is due after half a poll, the next after a whole one.
    let sweeping = Timing {
        poll: Duration::from_secs(600),
        sweep: Duration::from_millis(100),
        ..TIMING
    };
    let coordinator = start(&doc, 50, sweeping);
    wait_for("the socket", || doc.remote.sockets() > 0).await;
    doc.commit(&BASE.replace("Third", "3rd"));
    wait_for("a try", || doc.remote.pushes() > 0).await;
    let tries = settled("trying", || doc.remote.pushes()).await;
    let checks = doc.remote.checks();
    // One more is fine: the first may not have known the remote's state.
    assert!(tries <= 2, "{tries} tries");
    wait_for("more sweeps", || doc.remote.checks() > checks + 3).await;
    assert_eq!(doc.remote.pushes(), tries);

    // A change on either side, or the user, doesn't have to wait.
    doc.comment_on_remote("c1");
    wait_for("a try for the comment", || doc.remote.pushes() > tries).await;
    doc.remote.refuse_pushes(None);
    coordinator.sync_all();
    wait_for("the push", || doc.is_current()).await;
}

impl Shared {
    /// Its remote's URL and `doc_id`.
    fn origin(&self) -> (String, String) {
        let config = self.store.read_config().unwrap();
        let origin = &config.remotes["origin"];
        (origin.url.clone(), origin.doc_id.clone())
    }

    /// As if the user hadn't been asked about uploads.
    fn undecide(&self) {
        let (url, id) = self.origin();
        consent::forget(&url, &id);
        consent::set_up(&url, &id).unwrap();
    }

    fn decide(&self, may_upload: bool) {
        let (url, id) = self.origin();
        consent::decide(&[(&url, &id)], may_upload).unwrap();
    }

    fn may_upload(&self) -> Option<bool> {
        let (url, id) = self.origin();
        consent::of(&url, &id).unwrap().upload
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_uploaded_until_the_user_allows_it() {
    let doc = Shared::new().await;
    doc.undecide();
    let ours = doc.commit(&BASE.replace("Third", "3rd"));
    let server = doc.remote.store();
    let theirs = commit(&server, &contributor("Bob"), &BASE.replace("First", "1st"));
    // The second time as after a restart.
    for _ in 0..2 {
        let coordinator = start(&doc, 50, TIMING);
        wait_for("the sync", || {
            coordinator.last(&doc.id).is_some_and(|l| l.report.held)
        })
        .await;
        let merged = doc.store.read_working_copy().unwrap();
        assert!(merged.contains("1st") && merged.contains("3rd"), "{merged}");
        doc.commit(&merged.replace("Second", "2nd"));
        coordinator.sync_all();
        let last = coordinator.sync_now(&doc.id).await.unwrap();
        assert!(last.report.held && !last.report.pushed);
        tokio::time::sleep(A_WHILE).await;
        assert_eq!(
            (doc.remote.pushes(), doc.remote.head()),
            (0, theirs.clone())
        );
        assert_eq!(doc.may_upload(), None, "still for the user to decide");
        let held = coordinator.catalog.held();
        assert!(held.len() == 1 && held[0].is_known_remote);
        doc.store.overwrite_working_copy(&merged).unwrap();
        doc.commit(&merged);
    }
    let coordinator = start(&doc, 50, TIMING);
    wait_for("the sync", || coordinator.last(&doc.id).is_some()).await;
    doc.decide(false);
    wait_for("the answer", || coordinator.catalog.held().is_empty()).await;
    coordinator.sync_now(&doc.id).await.unwrap();
    assert_eq!(doc.remote.pushes(), 0);

    // No other change is needed.
    doc.decide(true);
    wait_for("the push", || doc.is_current()).await;
    let ancestors = doc.remote.store();
    assert!(crate::cli::is_ancestor(&ancestors, &ours, &doc.remote.head()).unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cold_document_is_uploaded_soon_after_it_is_allowed() {
    let doc = Shared::new().await;
    doc.undecide();
    let head = doc.commit(&BASE.replace("Third", "3rd"));
    let coordinator = start(&doc, 0, TIMING);
    wait_for("the sync", || {
        coordinator.last(&doc.id).is_some_and(|l| l.report.held)
    })
    .await;
    doc.decide(true);
    wait_for("the push", || doc.remote.head() == head).await;
}

/// Being in sync is no answer, however often the daemon sees it.
#[tokio::test(flavor = "multi_thread")]
async fn an_up_to_date_document_waits_for_the_user_too() {
    let doc = Shared::new().await;
    doc.undecide();
    let coordinator = start(&doc, 50, TIMING);
    wait_for("the check", || doc.remote.checks() > 0).await;
    let last = coordinator.sync_now(&doc.id).await.unwrap();
    assert!(!last.report.held, "nothing to upload yet");
    assert_eq!(coordinator.catalog.held().len(), 1);

    // It receives what is new.
    let server = doc.remote.store();
    let theirs = BASE.replace("First", "1st");
    let head = commit(&server, &contributor("Bob"), &theirs);
    doc.remote.announce();
    wait_for("the remote's commit", || doc.is_current()).await;

    let ours = doc.commit(&theirs.replace("Third", "3rd"));
    wait_for("the sync", || {
        coordinator.last(&doc.id).is_some_and(|l| l.report.held)
    })
    .await;
    // As after a restart.
    let coordinator = start(&doc, 50, TIMING);
    wait_for("the sync", || {
        coordinator.last(&doc.id).is_some_and(|l| l.report.held)
    })
    .await;
    tokio::time::sleep(A_WHILE).await;
    assert_eq!((doc.remote.pushes(), doc.remote.head()), (0, head));
    assert_eq!(doc.may_upload(), None);

    doc.decide(true);
    wait_for("the push", || doc.remote.head() == ours).await;
}

/// It came with a git checkout or a bundle.
#[tokio::test(flavor = "multi_thread")]
async fn a_remote_never_used_from_this_machine_is_not_contacted() {
    let doc = Shared::new().await;
    let (url, id) = doc.origin();
    consent::forget(&url, &id);
    let head = doc.commit(&BASE.replace("Third", "3rd"));
    let coordinator = start(&doc, 50, TIMING);
    wait_for("the index", || !coordinator.catalog.held().is_empty()).await;
    coordinator.sync_all();
    let error = coordinator.sync_now(&doc.id).await.unwrap_err();
    assert!(error.to_string().contains("daemon allow"), "{error}");
    tokio::time::sleep(A_WHILE).await;
    let asked = (doc.remote.checks(), doc.remote.pulls(), doc.remote.pushes());
    assert_eq!((asked, doc.remote.sockets()), ((0, 0, 0), 0));
    doc.decide(true);
    wait_for("the push", || doc.remote.head() == head).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_made_after_choosing_to_keep_it_local_is_not_pushed() {
    let doc = Shared::new().await;
    let before = doc.remote.head();
    doc.commit(&BASE.replace("Third", "3rd"));
    // Called between the fetch and the push, and so after the first look.
    let keep = |_: &crate::sync::SyncReport| doc.decide(false);
    let request = SyncRequest {
        on_applied: Some(&keep),
        ..Default::default()
    };
    let last = Syncer::default().sync(&doc.id, &doc.store, request).await;
    assert!(last.unwrap().report.held);
    assert_eq!((doc.remote.pushes(), doc.remote.head()), (0, before));
    // And after that look, by the one under the lock.
    let config = doc.store.read_config().unwrap();
    let check = || {
        let origin = &config.remotes["origin"];
        crate::sync::ensure_may_push(&doc.store, "origin", origin, Some(&doc.id))
    };
    let error = check().unwrap_err().to_string();
    assert!(error.contains("uploading was turned off"), "{error}");
    doc.decide(true);
    check().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_by_hand_is_no_answer() {
    let doc = Shared::new().await;
    doc.undecide();
    doc.commit(&BASE.replace("Third", "3rd"));
    let coordinator = start(&doc, 50, TIMING);
    wait_for("the sync", || {
        coordinator.last(&doc.id).is_some_and(|l| l.report.held)
    })
    .await;
    cli::push_to_remote(&doc.store, "origin").await.unwrap();
    let pushed = doc.remote.head();
    assert!(doc.is_current());
    doc.remote.announce();
    tokio::time::sleep(A_WHILE).await;
    assert_eq!(doc.may_upload(), None);
    doc.commit(&BASE.replace("Third", "Private"));
    tokio::time::sleep(A_WHILE).await;
    assert_eq!((doc.remote.pushes(), doc.remote.head()), (1, pushed));
}

/// Its first signal never came, as the index couldn't be read.
#[tokio::test(flavor = "multi_thread")]
async fn sync_starts_even_if_the_catalog_could_not_load_at_first() {
    let doc = Shared::new().await;
    let registry = doc.registry();
    let catalog = Catalog::new(registry.clone());
    let coordinator = Arc::new(Coordinator::new(catalog, registry, TIMING));
    coordinator.start();
    wait_for("a check", || doc.remote.checks() > 0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cold_document_whose_server_is_gone_waits_between_tries() {
    let doc = Shared::new().await;
    let mut config = doc.store.read_config().unwrap();
    config.remotes.get_mut("origin").unwrap().url = "http://127.0.0.1:1".into();
    doc.store.write_config(&config).unwrap();
    consent::set_up("http://127.0.0.1:1", &doc.origin().1).unwrap();
    let registry = doc.registry();
    let catalog = Catalog::new(registry.clone());
    catalog.set_max_active(0);
    let slow = Timing {
        poll: Duration::from_secs(600),
        ..TIMING
    };
    let coordinator = Arc::new(Coordinator::new(catalog.clone(), registry, slow));
    spawn_blocking(move || catalog.refresh()).await.unwrap();
    let local = read_local(&doc.store).unwrap();
    coordinator.note_failure(&doc.id, local, None);
    let due = |c: &Coordinator| c.failures.lock().unwrap()[&doc.id].retry_at;
    let past = Instant::now();
    coordinator
        .failures
        .lock()
        .unwrap()
        .get_mut(&doc.id)
        .unwrap()
        .retry_at = past;
    let ids = HashSet::from([doc.id.clone()]);
    coordinator.clone().check(ids, false).await;
    wait_for("the next try to be put off", || due(&coordinator) > past).await;
}

/// However long the error and the details are.
#[test]
fn a_long_error_never_loses_how_to_get_discarded_text_back() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().join("a".repeat(120));
    std::fs::create_dir(&dir).unwrap();
    let store = Store::init(&dir, "plan").unwrap();
    let error = crate::sync::tests::failed_after_two_merges(
        anyhow::anyhow!("server error: {}", "é".repeat(5000)),
        &store,
    );
    let text = describe(&error);
    assert!(text.starts_with("server error: é"), "{text}");
    for rev in ["0123456789ab", "ba9876543210"] {
        assert!(text.contains(&format!("plan.md {rev}")), "{rev}: {text}");
    }
    assert!(!text.contains('\n'), "{text}");
    assert!(text.chars().filter(|c| *c == 'é').count() < MAX_ERROR);

    let plain = describe(&anyhow::anyhow!("a\n{}", "é".repeat(5000)));
    assert!(plain.starts_with("a é") && plain.ends_with('…'), "{plain}");
    assert_eq!(plain.chars().count(), MAX_ERROR + 1);
}

/// A server that takes long to say why it left out some documents holds up no
/// others.
#[tokio::test(flavor = "multi_thread")]
async fn documents_that_the_server_leaves_out_hold_up_no_others() {
    use serde_json::{json, Value};
    let asked = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = asked.clone();
    let answer = move |axum::Json(req): axum::Json<Value>| {
        let query = req["query"].as_str().unwrap().to_string();
        let is_state = query.contains("documentSyncStates(");
        let is_pull = query.contains("pull(");
        if !is_state {
            let name = if is_pull { "pull" } else { "document" };
            let id = &req["variables"]["id"];
            seen.lock().unwrap().push(format!("{name} {id}"));
        }
        async move {
            if !is_state && !is_pull {
                std::future::pending::<()>().await;
            }
            let state = json!({ "docId": "here", "head": "f".repeat(64), "commentsDigest": "" });
            axum::Json(match is_state {
                true => json!({ "data": { "documentSyncStates": [state] } }),
                false => json!({ "errors": [{ "message": "not now" }] }),
            })
        }
    };
    let app = axum::Router::new().route("/graphql", axum::routing::post(answer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });

    let tmp = tempfile::tempdir().unwrap();
    for id in ["here", "gone"] {
        let store = Store::init(tmp.path(), id).unwrap();
        commit(&store, &contributor("Ann"), BASE);
        let mut config = store.read_config().unwrap();
        let origin = verso_core::store::RemoteConfig {
            url: url.clone(),
            doc_id: id.into(),
            ..Default::default()
        };
        config.remotes.insert("origin".into(), origin);
        store.write_config(&config).unwrap();
        consent::set_up(&url, id).unwrap();
        register(&store);
    }
    let registry = DocRegistry::daemon_under(tmp.path());
    let catalog = Catalog::new(registry.clone());
    // Only the sweep at the start.
    catalog.set_max_active(0);
    let coordinator = Arc::new(Coordinator::new(catalog.clone(), registry, TIMING));
    catalog.start();
    coordinator.start();

    let has = |what: &str| asked.lock().unwrap().iter().any(|a| a == what);
    wait_for("the question", || has("document \"gone\"")).await;
    let since = Instant::now();
    wait_for("the pull", || has("pull \"here\"")).await;
    assert!(since.elapsed() < ANSWER_TIMEOUT / 2, "it waited");
}
