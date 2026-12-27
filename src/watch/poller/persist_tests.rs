// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11381 WAT.2: handlers return what to save; the manager writes it.

use std::path::Path;

use super::*;
use crate::watch::WatchManager;
use crate::watch::storage;
use crate::watch::types::WatchOptions;

fn watch(id: &str) -> Watch {
    let now = OffsetDateTime::now_utc();
    Watch {
        options: WatchOptions::default(),
        snapshots: Vec::new(),
        consecutive_errors: 0,
        interval_secs: 7200,
        created_at: now,
        url: String::from("https://x.test/p"),
        id: id.to_owned(),
        selector: None,
        last_etag: None,
        last_last_modified: None,
        last_check_at: None,
        last_change_at: None,
    }
}

fn manager() -> (WatchManager, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mgr = WatchManager::with_storage_dir(dir.path().to_owned()).unwrap();
    (mgr, dir)
}

fn changed(w: Watch, snapshots: &Path) -> Polled {
    let body = bytes::Bytes::from_static(b"new page text");
    handle_body(w, &body, None, None, snapshots)
}

fn snapshot_files(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, Iterator::count)
}

/// A changed page's handler returns its snapshot body instead of writing it;
/// no other handler owes a body. (A handler takes no storage directory, so it
/// cannot write a watch file.)
#[test]
fn no_handler_writes_to_disk() {
    let url = "https://x.test/p";
    let snapshots = tempfile::tempdir().unwrap();
    let w = watch("nowrite01");

    let polled = changed(w.clone(), snapshots.path());
    assert_eq!(snapshot_files(snapshots.path()), 0, "the body was written");
    let (hash, body) = polled.body.expect("a changed page owes its body");
    assert_eq!(hash, crate::watch::diff::sha256_hex(&body));

    let owed = [
        handle_not_modified(w.clone()).body,
        handle_backoff(w.clone(), 429).body,
        handle_fetch_error(w.clone(), "boom".to_owned()).body,
        handle_robots_skip(w, url, Reason::Disallowed).body,
    ];
    assert!(owed.iter().all(Option::is_none), "a body is owed: {owed:?}");
}

/// Register `w` as the manager would: its file through the store, its entry in
/// the table. Returns the version a poll of it starts from.
async fn register(mgr: &WatchManager, w: &Watch) -> String {
    let mut budget = crate::watch::store::Budget::new(std::time::Duration::from_secs(1));
    let version = mgr
        .store
        .begin(&mut budget)
        .unwrap()
        .create(w, None)
        .unwrap();
    mgr.watches.write().await.insert(
        w.id.clone(),
        crate::watch::store::Versioned {
            watch: w.clone(),
            version: version.clone(),
        },
    );
    version
}

/// Losing a poll to another writer is normal with several managers: it is not
/// sent to subscribers as an error, and the manager's table is left alone.
#[tokio::test]
async fn a_poll_that_lost_to_another_writer_is_not_reported_as_an_error() {
    let (mgr, _dir) = manager();
    let w = watch("stale0001");
    let mut polled = handle_not_modified(w.clone());
    polled.version = register(&mgr, &w).await;
    // Another writer saved the watch after the poll started: a new token.
    mgr.store.put(&w);
    let mut events = mgr.subscribe();

    mgr.apply_results(vec![polled]).await;

    assert!(
        matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ),
        "a lost poll was broadcast"
    );
}

/// The manager saves a registered watch's result.
#[tokio::test]
async fn the_manager_saves_the_result_of_a_registered_watch() {
    let (mgr, _dir) = manager();
    let w = watch("saved001");
    let mut polled = handle_not_modified(w.clone());
    polled.version = register(&mgr, &w).await;
    mgr.apply_results(vec![polled]).await;
    let saved = storage::load_watch(mgr.store.dir(), &w.id);
    assert!(
        saved.is_some_and(|saved| saved.last_check_at.is_some()),
        "the manager did not save the checked watch"
    );
}

/// A changed page's body is saved with its watch, and only then.
#[tokio::test]
async fn the_manager_saves_the_body_with_the_watch() {
    let (mgr, _dir) = manager();
    let w = watch("saved002");
    let mut polled = changed(w.clone(), &mgr.store.snapshot_dir());
    polled.version = register(&mgr, &w).await;
    let hash = polled.body.as_ref().map(|(hash, _)| hash.clone()).unwrap();
    mgr.apply_results(vec![polled]).await;
    assert!(storage::load_snapshot_body(&mgr.store.snapshot_dir(), &hash).is_some());
    let saved = storage::load_watch(mgr.store.dir(), &w.id).expect("a saved watch");
    assert_eq!(
        saved.snapshots.first().map(|s| s.sha256.clone()),
        Some(hash)
    );
}

/// A result for a watch removed during its poll leaves nothing on disk.
#[tokio::test]
async fn a_removed_watchs_result_leaves_nothing_on_disk() {
    let (mgr, _dir) = manager();
    let w = watch("gone0002");
    // Not in the table: it was removed while the poll ran.
    let polled = changed(w.clone(), &mgr.store.snapshot_dir());
    mgr.apply_results(vec![polled]).await;
    let table_len = mgr.list().await.len();
    let file_left = storage::load_watch(mgr.store.dir(), &w.id).is_some();
    let snapshots_left = snapshot_files(&mgr.store.snapshot_dir());
    assert_eq!(
        (table_len, file_left, snapshots_left),
        (0, false, 0),
        "table size, watch file left, snapshot files left"
    );
}

/// The public persist stops at a failed body write: it reports an error event
/// and leaves the stored watch as it was (no new snapshot named, nothing
/// advanced). The watch is on disk at the version the poll started from, so
/// the failure is the write, not the version check.
#[test]
fn a_failed_snapshot_write_stops_persist_with_an_error_event() {
    let storage_dir = tempfile::tempdir().unwrap();
    // A file where the store's snapshot directory must be: no body can be
    // saved there.
    let snapshots = storage_dir.path().join("snapshots");
    std::fs::write(&snapshots, b"in the way").unwrap();
    let w = watch("persist01");
    let store = crate::watch::store::Store::new(storage_dir.path().to_path_buf());
    let mut polled = changed(w.clone(), &snapshots);
    polled.version = store.put(&w);

    let result = polled.persist(
        storage_dir.path(),
        &mut crate::watch::store::Budget::new(crate::watch::store::LOCK_BUDGET),
    );

    let WatchEvent::Error { error, .. } = &result.event else {
        panic!("expected an error event, got {:?}", result.event);
    };
    assert!(error.contains("snapshot"), "{error}");
    let stored = storage::load_watch(storage_dir.path(), &w.id).expect("the watch is still there");
    assert!(
        stored.snapshots.is_empty() && stored.last_check_at.is_none(),
        "the watch advanced after its snapshot failed"
    );
}

/// A save that fails at the store folder itself (a file where it must be) is
/// not recorded: the "already reported" marker stays unset, so the robots
/// warning is reported again. (The commit-time failures are the tests above.)
#[tokio::test]
async fn a_save_that_cannot_open_the_store_lets_the_robots_warning_be_reported_again() {
    let dir = tempfile::tempdir().unwrap();
    // A file where the storage directory must be: nothing can be saved.
    let blocked = dir.path().join("watches");
    std::fs::write(&blocked, b"in the way").unwrap();
    let mgr = WatchManager::with_storage_dir(blocked).unwrap();
    let w = watch("robots99");
    mgr.watches.write().await.insert(
        w.id.clone(),
        crate::watch::store::Versioned {
            watch: w.clone(),
            version: String::new(),
        },
    );
    let url = "https://x.test/private";

    let first = handle_robots_skip(w.clone(), url, Reason::Disallowed);
    assert!(matches!(first.result.event, WatchEvent::Error { .. }));
    mgr.apply_results(vec![first]).await;

    let again = handle_robots_skip(w, url, Reason::Disallowed);
    assert!(
        matches!(again.result.event, WatchEvent::Error { .. }),
        "the warning was reported once and never again: {:?}",
        again.result.event
    );
}

/// Guard: results are yielded as polls complete, not in a batch: with the
/// first poll held pending, a later one is yielded before it ends, and at most
/// `limit` polls run at a time.
#[tokio::test]
async fn bounded_yields_a_later_result_before_a_held_one_completes() {
    use futures::StreamExt as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let running = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let unblock = Arc::new(tokio::sync::Notify::new());
    let (live, highest, parked) = (
        Arc::clone(&running),
        Arc::clone(&peak),
        Arc::clone(&unblock),
    );
    let stream = bounded((0..40_u32).collect(), 4, move |n| {
        let (live, highest, parked) =
            (Arc::clone(&live), Arc::clone(&highest), Arc::clone(&parked));
        async move {
            let now = live.fetch_add(1, Ordering::SeqCst) + 1;
            highest.fetch_max(now, Ordering::SeqCst);
            if n == 0 {
                // The first poll ends only when the consumer lets it.
                parked.notified().await;
            } else {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            live.fetch_sub(1, Ordering::SeqCst);
            n
        }
    });
    let mut stream = std::pin::pin!(stream);

    let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("a result before the held poll ends")
        .expect("a result");
    assert_ne!(first, 0, "the held poll cannot be the first to be yielded");
    unblock.notify_one();
    let mut yielded = 1;
    while stream.next().await.is_some() {
        yielded += 1;
    }
    assert_eq!(yielded, 40);
    assert!(peak.load(Ordering::SeqCst) <= 4, "more than 4 ran at once");
}

/// Guard: the public helper's results follow the order of its input, whatever
/// order the polls end in.
#[tokio::test]
async fn bounded_in_order_keeps_the_input_order() {
    use futures::StreamExt as _;

    let stream = bounded_in_order((0..12_u64).collect(), 4, |n| async move {
        // The earlier the item, the later it ends.
        tokio::time::sleep(Duration::from_millis((12 - n) * 3)).await;
        n
    });
    let out: Vec<u64> = stream.collect().await;
    assert_eq!(out, (0..12_u64).collect::<Vec<_>>());
}

/// A failed persist hands back the watch it was given, not the snapshot that
/// was never saved or the new validators. The watch is on disk at the poll's
/// version and the store's snapshot folder is blocked, so the failure is the
/// body write.
#[test]
fn a_failed_persist_returns_the_watch_it_was_given() {
    let storage_dir = tempfile::tempdir().unwrap();
    let snapshots = storage_dir.path().join("snapshots");
    std::fs::write(&snapshots, b"in the way").unwrap();
    let given = watch("persist02");
    let store = crate::watch::store::Store::new(storage_dir.path().to_path_buf());
    let mut polled = changed(given.clone(), &snapshots);
    polled.version = store.put(&given);

    let result = polled.persist(
        storage_dir.path(),
        &mut crate::watch::store::Budget::new(crate::watch::store::LOCK_BUDGET),
    );

    assert!(
        result.updated_watch.snapshots.is_empty(),
        "the result names a snapshot that was never saved"
    );
    assert_eq!(result.updated_watch.last_check_at, given.last_check_at);
}

/// RED: fails on the code it follows (the "already reported" marker is set by
/// the handler, before anything is committed, so a second uncommitted outcome
/// is quiet).
#[test]
fn an_uncommitted_robots_outcome_marks_nothing() {
    let url = "https://x.test/private";
    let w = watch("robots77");

    let first = handle_robots_skip(w.clone(), url, Reason::Disallowed);
    assert!(matches!(first.result.event, WatchEvent::Error { .. }));
    let second = handle_robots_skip(w, url, Reason::Disallowed);

    assert!(
        matches!(second.result.event, WatchEvent::Error { .. }),
        "the first outcome was never committed, so it is reported again: {:?}",
        second.result.event
    );
}

/// Two overlapping polls of one watch both saw the marker unset: only the one
/// that sets it reports the warning.
#[test]
fn only_one_of_two_overlapping_robots_outcomes_reports() {
    let url = "https://x.test/private";
    let w = watch("robots55");

    let first = handle_robots_skip(w.clone(), url, Reason::Disallowed);
    let second = handle_robots_skip(w.clone(), url, Reason::Disallowed);
    let (first, _) = first.settle(Ok(Written::Saved));
    let (second, _) = second.settle(Ok(Written::Saved));
    forget_watch(&w.id);

    assert!(matches!(first.event, WatchEvent::Error { .. }));
    assert!(
        matches!(second.event, WatchEvent::Checked { .. }),
        "reported twice: {:?}",
        second.event
    );
}

/// MIK-11423.STORE.5: a watch holding one old snapshot (body on disk) that keeps
/// at most one; returns it with the old body's name.
fn watch_with_old_body(mgr: &WatchManager, id: &str) -> (Watch, String) {
    let old = b"old page text";
    let hash = crate::watch::diff::sha256_hex(old);
    let mut w = watch(id);
    w.options.max_snapshots = 1;
    w.snapshots.push(crate::watch::types::WatchSnapshot {
        sha256: hash.clone(),
        captured_at: OffsetDateTime::now_utc(),
        size: old.len(),
    });
    let mut budget = crate::watch::store::Budget::new(std::time::Duration::from_secs(1));
    let mut txn = mgr.store.begin(&mut budget).unwrap();
    txn.write_body(&hash, old).unwrap();
    (w, hash)
}

/// Commit a changed-page poll of `w` (started from `version`) through the
/// store, as the manager does.
fn commit_changed_poll(mgr: &WatchManager, w: &Watch, version: String) {
    let mut polled = changed(w.clone(), &mgr.store.dir().join("snapshots"));
    polled.version = version;
    let mut budget = crate::watch::store::Budget::new(std::time::Duration::from_secs(1));
    let written = polled.write(&mgr.store, &mut budget).unwrap();
    assert!(matches!(written, Written::Saved), "the poll did not save");
}

/// A poll that prunes a snapshot leaves its body on disk only while a watch
/// names it: with none left, the body goes without any watch being removed.
#[test]
fn a_poll_that_prunes_a_snapshot_collects_its_body() {
    let (mgr, _dir) = manager();
    let (w, old_hash) = watch_with_old_body(&mgr, "prune0001");
    let mut budget = crate::watch::store::Budget::new(std::time::Duration::from_secs(1));
    let version = mgr
        .store
        .begin(&mut budget)
        .unwrap()
        .create(&w, None)
        .unwrap();

    commit_changed_poll(&mgr, &w, version);

    let snapshots = mgr.store.dir().join("snapshots");
    assert!(
        !snapshots.join(&old_hash).exists(),
        "the pruned body is still on disk"
    );
    assert_eq!(snapshot_files(&snapshots), 1, "only the new body stays");
}

/// The pruned body stays while another watch of the same folder still names it.
#[test]
fn a_pruned_body_another_watch_names_stays() {
    let (mgr, _dir) = manager();
    let (w, old_hash) = watch_with_old_body(&mgr, "prune0002");
    let mut other = w.clone();
    other.id = "prune0003".to_owned();
    let mut budget = crate::watch::store::Budget::new(std::time::Duration::from_secs(1));
    let mut txn = mgr.store.begin(&mut budget).unwrap();
    let version = txn.create(&w, None).unwrap();
    let other_version = txn.create(&other, None).unwrap();
    drop(txn);

    commit_changed_poll(&mgr, &w, version);
    let snapshots = mgr.store.dir().join("snapshots");
    assert!(
        snapshots.join(&old_hash).exists(),
        "a body another watch names was collected"
    );

    // Once the last watch naming it prunes it too, the body goes.
    commit_changed_poll(&mgr, &other, other_version);
    assert!(
        !snapshots.join(&old_hash).exists(),
        "the body stayed after its last reference was pruned"
    );
}

/// A collection that fails (here: a sibling watch file that cannot be read)
/// never fails the poll: the poll's watch and new body are saved, and the
/// pruned body is left for the next prune or removal.
#[test]
fn a_failed_collection_does_not_fail_the_poll() {
    let (mgr, _dir) = manager();
    let (w, old_hash) = watch_with_old_body(&mgr, "prune0004");
    let mut budget = crate::watch::store::Budget::new(std::time::Duration::from_secs(1));
    let version = mgr
        .store
        .begin(&mut budget)
        .unwrap()
        .create(&w, None)
        .unwrap();
    std::fs::write(mgr.store.dir().join("garbage1.json"), b"not json").unwrap();

    commit_changed_poll(&mgr, &w, version);

    let saved = storage::load_watch(mgr.store.dir(), &w.id).expect("the watch was saved");
    assert_eq!(saved.snapshots.len(), 1, "the pruned list was not saved");
    assert_ne!(
        saved.snapshots[0].sha256, old_hash,
        "the new snapshot is first"
    );
    let snapshots = mgr.store.dir().join("snapshots");
    assert!(
        snapshots.join(&saved.snapshots[0].sha256).exists(),
        "the new body was not saved"
    );
}

/// MIK-11450 UPB.11 (PR 574): a cycle runs at most the poll concurrency of
/// polls at once, and with more watches due than that it does reach it.
#[tokio::test(flavor = "current_thread")]
async fn a_cycle_runs_exactly_the_poll_concurrency_of_polls_at_once() {
    use futures::StreamExt as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let running = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let (live, highest) = (Arc::clone(&running), Arc::clone(&peak));
    let due: Vec<Watch> = (0..4 * MAX_CONCURRENT_POLLS)
        .map(|n| watch(&format!("conc{n:04}")))
        .collect();
    let total = due.len();
    // Why the peak equals the limit exactly, and why this must not be
    // "simplified" back to a barrier or a sleep. buffer_unordered, on each poll
    // of the stream, first admits new polls until its limit is reached and only
    // then polls the admitted ones. Each admitted poll runs to its first yield
    // (after it counted itself) and cannot finish: it yields 16 times, and the
    // runtime is current_thread, so nothing else makes progress meanwhile. All
    // `limit` polls are therefore counted before any one of them ends, which
    // makes the peak the limit itself: a limit of 9 gives 9, a limit of 7 gives
    // 7. (A barrier of size 8 hid the upward case: its last arrival is released
    // at once and decrements before the next poll starts, so the peak could
    // never pass 8.) The explicit flavour is part of the proof; a multi-thread
    // runtime would make the count depend on scheduling.
    let stream = pending_results_with(due, move |_| {
        let (live, highest) = (Arc::clone(&live), Arc::clone(&highest));
        async move {
            let now = live.fetch_add(1, Ordering::SeqCst) + 1;
            highest.fetch_max(now, Ordering::SeqCst);
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            live.fetch_sub(1, Ordering::SeqCst);
        }
    });
    let finished = stream.count().await;
    assert_eq!(finished, total);
    assert_eq!(peak.load(Ordering::SeqCst), MAX_CONCURRENT_POLLS);
}

/// MIK-11450 UPB.11 (PR 574): the manager applies each result as the stream
/// yields it, before asking for the next one. The stream notes, when asked for
/// the second result, whether the first one has already been applied.
#[tokio::test]
async fn the_manager_applies_each_result_before_asking_for_the_next() {
    let (mgr, _dir) = manager();
    let mut started = std::collections::HashMap::new();
    let mut items = Vec::new();
    for id in ["apply0001", "apply0002"] {
        let w = watch(id);
        started.insert(w.id.clone(), register(&mgr, &w).await);
        items.push(handle_not_modified(w));
    }
    let events = mgr.subscribe();
    let first_was_applied = std::cell::Cell::new(None);
    let noted = &first_was_applied;
    let stream = futures::stream::unfold(
        (0_usize, items, events),
        move |(asked, mut items, mut events)| async move {
            if asked == 1 {
                let event = events.try_recv();
                noted.set(Some(
                    matches!(&event, Ok(WatchEvent::Checked { id, .. }) if id == "apply0001"),
                ));
            }
            if items.is_empty() {
                None
            } else {
                Some((items.remove(0), (asked + 1, items, events)))
            }
        },
    );
    mgr.apply_pending(stream, &started).await;
    assert_eq!(
        first_was_applied.get(),
        Some(true),
        "the first result was not applied before the second was asked for"
    );
}
