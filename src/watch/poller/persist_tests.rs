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

/// The manager saves a registered watch's result.
#[tokio::test]
async fn the_manager_saves_the_result_of_a_registered_watch() {
    let (mgr, _dir) = manager();
    let w = watch("saved001");
    mgr.watches.write().await.insert(w.id.clone(), w.clone());
    mgr.apply_results(vec![handle_not_modified(w.clone())])
        .await;
    let saved = storage::load_watch(&mgr.storage_dir, &w.id);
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
    mgr.watches.write().await.insert(w.id.clone(), w.clone());
    let polled = changed(w.clone(), &mgr.snapshot_dir);
    let hash = polled.body.as_ref().map(|(hash, _)| hash.clone()).unwrap();
    mgr.apply_results(vec![polled]).await;
    assert!(storage::load_snapshot_body(&mgr.snapshot_dir, &hash).is_some());
    let saved = storage::load_watch(&mgr.storage_dir, &w.id).expect("a saved watch");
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
    let polled = changed(w.clone(), &mgr.snapshot_dir);
    mgr.apply_results(vec![polled]).await;
    let table_len = mgr.list().await.len();
    let file_left = storage::load_watch(&mgr.storage_dir, &w.id).is_some();
    let snapshots_left = snapshot_files(&mgr.snapshot_dir);
    assert_eq!(
        (table_len, file_left, snapshots_left),
        (0, false, 0),
        "table size, watch file left, snapshot files left"
    );
}

/// RED: fails on the code it follows (the public persist keeps writing the
/// watch after the snapshot write failed, and returns the original event).
#[test]
fn a_failed_snapshot_write_stops_persist_with_an_error_event() {
    let storage_dir = tempfile::tempdir().unwrap();
    let blocked = tempfile::tempdir().unwrap();
    // A file where the snapshot directory must be: nothing can be saved there.
    let snapshots = blocked.path().join("snapshots");
    std::fs::write(&snapshots, b"in the way").unwrap();
    let w = watch("persist01");

    let result = changed(w.clone(), &snapshots).persist(storage_dir.path(), &snapshots);

    assert!(
        matches!(result.event, WatchEvent::Error { .. }),
        "{:?}",
        result.event
    );
    assert!(
        storage::load_watch(storage_dir.path(), &w.id).is_none(),
        "the watch was written after its snapshot failed"
    );
}

/// RED: fails on the code it follows (a failed save leaves the "already
/// reported" marker set, so the robots warning is never reported again).
#[tokio::test]
async fn a_failed_save_lets_the_robots_warning_be_reported_again() {
    let dir = tempfile::tempdir().unwrap();
    // A file where the storage directory must be: nothing can be saved.
    let blocked = dir.path().join("watches");
    std::fs::write(&blocked, b"in the way").unwrap();
    let mgr = WatchManager::with_storage_dir(blocked).unwrap();
    let w = watch("robots99");
    mgr.watches.write().await.insert(w.id.clone(), w.clone());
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

/// Guard: polls run at most `limit` at a time and each result is yielded as it
/// completes, so a caller that applies one result before asking for the next
/// holds no more than `limit` changed bodies.
#[tokio::test]
async fn bounded_runs_at_most_the_limit_at_a_time() {
    use futures::StreamExt as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let running = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let (live, highest) = (Arc::clone(&running), Arc::clone(&peak));
    let stream = bounded((0..40_u32).collect(), 4, move |n| {
        let (live, highest) = (Arc::clone(&live), Arc::clone(&highest));
        async move {
            let now = live.fetch_add(1, Ordering::SeqCst) + 1;
            highest.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(5)).await;
            live.fetch_sub(1, Ordering::SeqCst);
            n
        }
    });
    let mut stream = std::pin::pin!(stream);
    let mut yielded = 0;
    while stream.next().await.is_some() {
        yielded += 1;
    }
    assert_eq!(yielded, 40);
    assert!(peak.load(Ordering::SeqCst) <= 4, "more than 4 ran at once");
}

/// RED: fails on the code it follows (a failed persist still hands back the
/// watch with the snapshot that was never saved, and the new validators).
#[test]
fn a_failed_persist_returns_the_watch_it_was_given() {
    let storage_dir = tempfile::tempdir().unwrap();
    let blocked = tempfile::tempdir().unwrap();
    let snapshots = blocked.path().join("snapshots");
    std::fs::write(&snapshots, b"in the way").unwrap();
    let given = watch("persist02");

    let result = changed(given.clone(), &snapshots).persist(storage_dir.path(), &snapshots);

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
