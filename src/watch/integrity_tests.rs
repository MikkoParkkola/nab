//! MIK-11423: integrity of the watch store with several managers or processes
//! on one folder. These tests use only what main already has (the storage
//! functions, `Polled::write`, `WatchManager::remove`), so each one fails on
//! main for the reason it names.

use std::sync::Arc;
use std::time::Duration;

use time::OffsetDateTime;

use super::WatchManager;
use super::poller::{PollResult, Polled};
use super::storage;
use super::store::{Budget, Store};
use super::types::{Watch, WatchEvent, WatchOptions, WatchSnapshot};

fn watch(id: &str, url: &str) -> Watch {
    Watch {
        id: id.into(),
        url: url.into(),
        selector: None,
        interval_secs: 3600,
        created_at: OffsetDateTime::now_utc(),
        last_check_at: None,
        last_change_at: None,
        last_etag: None,
        last_last_modified: None,
        snapshots: vec![],
        consecutive_errors: 0,
        options: WatchOptions::default(),
    }
}

fn snapshot(hash: &str) -> WatchSnapshot {
    WatchSnapshot {
        sha256: hash.into(),
        captured_at: OffsetDateTime::now_utc(),
        size: 4,
    }
}

/// A finished poll of `w` that owes a body under `hash`, started when the
/// watch's file carried `version`.
fn poll_of(w: &Watch, hash: &str, version: &str) -> Polled {
    let mut updated = w.clone();
    updated.snapshots = vec![snapshot(hash)];
    let mut polled = Polled::new(
        PollResult {
            id: w.id.clone(),
            event: WatchEvent::Checked {
                id: w.id.clone(),
                changed: true,
            },
            updated_watch: updated,
        },
        Some((hash.to_owned(), b"page".to_vec())),
    );
    polled.version = version.to_owned();
    polled
}

/// Write `w` through the store, as a manager would; returns its version.
fn create(dir: &std::path::Path, w: &Watch) -> String {
    let store = Store::new(dir.to_owned());
    let mut txn = store
        .begin(&mut Budget::new(Duration::from_secs(1)))
        .unwrap();
    txn.create(w, None).unwrap()
}

fn manager(dir: &tempfile::TempDir) -> Arc<WatchManager> {
    Arc::new(WatchManager::with_storage_dir(dir.path().to_owned()).unwrap())
}

#[test]
fn a_stale_poll_does_not_recreate_a_watch_another_manager_removed() {
    let dir = tempfile::tempdir().unwrap();
    let w = watch("stale001", "https://x.test/a");
    let version = create(dir.path(), &w);
    // The poll started while the watch existed; another manager then removed it.
    let mut poll = poll_of(&w, "h1", &version);
    storage::delete_watch(dir.path(), &w.id).unwrap();

    let _ = poll.write(&Store::new(dir.path().to_owned()));

    assert!(
        storage::load_watch(dir.path(), &w.id).is_none(),
        "the stale poll brought the removed watch back"
    );
}

#[test]
fn a_poll_of_a_replaced_watch_does_not_overwrite_the_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let old = watch("same0001", "https://x.test/old");
    let version = create(dir.path(), &old);
    let mut poll = poll_of(&old, "h2", &version);
    // Deleted, then a new watch took the same id before the old poll finished.
    storage::delete_watch(dir.path(), &old.id).unwrap();
    let new = watch("same0001", "https://x.test/new");
    create(dir.path(), &new);

    let _ = poll.write(&Store::new(dir.path().to_owned()));

    let stored = storage::load_watch(dir.path(), &new.id).expect("the new watch");
    assert_eq!(
        stored.url, "https://x.test/new",
        "the old poll overwrote it"
    );
}

#[tokio::test]
async fn a_failed_file_delete_leaves_the_watch_registered() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = manager(&dir);
    let w = watch("stuck001", "https://x.test/s");
    mgr.watches.write().await.insert(
        w.id.clone(),
        super::Tracked {
            watch: w.clone(),
            version: String::new(),
        },
    );
    // A directory where the file should be: the delete cannot succeed.
    std::fs::create_dir(dir.path().join("stuck001.json")).unwrap();

    let removed = mgr.remove(&w.id).await;

    assert!(removed.is_err(), "the delete should have failed");
    assert!(
        mgr.get(&w.id).await.is_some(),
        "a failed delete dropped the watch from memory"
    );
}

#[tokio::test]
async fn a_remove_keeps_the_bodies_another_manager_still_names() {
    let dir = tempfile::tempdir().unwrap();
    let snaps = dir.path().join("snapshots");
    let mut first = watch("first001", "https://x.test/1");
    first.snapshots = vec![snapshot("hfirst")];
    storage::save_watch(dir.path(), &first).unwrap();
    storage::save_snapshot_body(&snaps, "hfirst", b"page").unwrap();
    let a = manager(&dir);

    // Another manager (or process) registers a watch after `a` loaded its table.
    let mut second = watch("secnd001", "https://x.test/2");
    second.snapshots = vec![snapshot("hsecond")];
    storage::save_watch(dir.path(), &second).unwrap();
    storage::save_snapshot_body(&snaps, "hsecond", b"page").unwrap();

    a.remove(&first.id).await.unwrap();

    assert!(
        storage::load_snapshot_body(&snaps, "hsecond").is_some(),
        "the remove deleted a body the other watch still names"
    );
}
