// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11423: integrity of the watch store with several managers or processes
//! on one folder. The first version of these tests (commit f5f0f97) used only
//! what main had and failed there for the reason each names; they now go
//! through the store, as the product does.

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
    Store::new(dir.path().to_owned()).remove(&w.id);

    let _ = poll.write(
        &Store::new(dir.path().to_owned()),
        &mut Budget::new(Duration::from_secs(1)),
    );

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
    Store::new(dir.path().to_owned()).remove(&old.id);
    let new = watch("same0001", "https://x.test/new");
    create(dir.path(), &new);

    let _ = poll.write(
        &Store::new(dir.path().to_owned()),
        &mut Budget::new(Duration::from_secs(1)),
    );

    let stored = storage::load_watch(dir.path(), &new.id).expect("the new watch");
    assert_eq!(
        stored.url, "https://x.test/new",
        "the old poll overwrote it"
    );
}

/// The file under the store lock decides, not the table: a watch another
/// process added is removable even when an unrelated file is damaged (the
/// refresh cannot read the folder), and the caller is told the collection
/// could not run.
#[tokio::test]
async fn a_watch_another_process_added_can_be_removed_past_a_damaged_file() {
    let dir = tempfile::tempdir().unwrap();
    let a = manager(&dir);
    let store = Store::new(dir.path().to_owned());
    store.put(&watch("added001", "https://x.test/added"));
    std::fs::write(dir.path().join("damaged1.json"), b"{ not json").unwrap();

    let result = a.remove(&"added001".to_owned()).await;

    let error = result.expect_err("the collection cannot run past a damaged file");
    assert!(format!("{error:#}").contains("was removed"), "{error:#}");
    assert!(
        storage::load_watch(dir.path(), &"added001".to_owned()).is_none(),
        "the watch is still stored"
    );
}

#[test]
fn a_batch_of_writes_behind_a_stuck_holder_pays_one_wait() {
    let dir = tempfile::tempdir().unwrap();
    let w = watch("batch001", "https://x.test/b");
    let version = create(dir.path(), &w);
    let holder = Store::new(dir.path().to_owned());
    let _held = holder
        .begin(&mut Budget::new(Duration::from_secs(1)))
        .unwrap();
    let store = Store::new(dir.path().to_owned());
    let mut shared = Budget::new(Duration::from_millis(200));
    let started = std::time::Instant::now();

    for _ in 0..4 {
        let mut poll = poll_of(&w, "hb", &version);
        assert!(poll.write(&store, &mut shared).is_err(), "the lock is held");
    }

    assert!(
        started.elapsed() < Duration::from_millis(800),
        "four writes behind one holder cost about one allowance, not four"
    );
}

/// A manager call that waits for a busy store must not stall the runtime: on a
/// single-threaded runtime a timer task keeps ticking while `list` waits. The
/// lock is held until the test releases it, not for a fixed time.
#[tokio::test]
async fn a_busy_store_does_not_stall_the_runtime() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let a = manager(&dir);
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let path = dir.path().to_owned();
    let holder = std::thread::spawn(move || {
        let store = Store::new(path);
        let _txn = store
            .begin(&mut Budget::new(Duration::from_secs(5)))
            .unwrap();
        held_tx.send(()).unwrap();
        let _ = release_rx.recv_timeout(Duration::from_secs(20));
    });
    held_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let ticks = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&ticks);
    let ticker = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(10)).await;
            counter.fetch_add(1, Ordering::SeqCst);
        }
    });
    let waiting = Arc::clone(&a);
    let list = tokio::spawn(async move { waiting.list().await });

    // The timer keeps ticking while `list` waits for the lock.
    tokio::time::timeout(Duration::from_secs(10), async {
        while ticks.load(Ordering::SeqCst) < 10 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the runtime stood still while the store was busy");
    assert!(!list.is_finished(), "list did not wait for the lock");

    release_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), list)
        .await
        .expect("list never finished after the release")
        .unwrap();
    ticker.abort();
    holder.join().unwrap();
}

/// A watch file written before the token existed carries no token. A caller's
/// stale copy of it must be refused up front, never polled and committed
/// against the empty token it happens to share.
#[tokio::test]
async fn a_stale_copy_of_a_legacy_watch_is_refused_and_the_file_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let snaps = dir.path().join("snapshots");
    let stored = watch("legacy01", "http://127.0.0.1:1/legacy");
    std::fs::write(
        dir.path().join("legacy01.json"),
        serde_json::to_vec(&stored).unwrap(),
    )
    .unwrap();
    let mut stale = stored.clone();
    stale.consecutive_errors = 3;

    let result = crate::watch::poller::poll_one(stale, dir.path(), &snaps).await;

    assert!(
        matches!(result.event, WatchEvent::Error { .. }),
        "{:?}",
        result.event
    );
    let on_disk = storage::load_watch(dir.path(), &"legacy01".to_owned()).unwrap();
    assert_eq!(on_disk.consecutive_errors, 0, "the stale copy overwrote it");
}

/// One snapshot folder per metadata folder: a helper given another folder is
/// refused before it fetches or writes anything.
#[tokio::test]
async fn a_poll_with_a_foreign_snapshot_folder_is_refused_before_any_write() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let w = watch("foreign01", "http://127.0.0.1:1/foreign");
    Store::new(dir.path().to_owned()).put(&w);

    let result = crate::watch::poller::poll_one(w.clone(), dir.path(), elsewhere.path()).await;

    let WatchEvent::Error { error, .. } = &result.event else {
        panic!("expected a refusal, got {:?}", result.event);
    };
    assert!(error.contains("snapshot"), "{error}");
    let on_disk = storage::load_watch(dir.path(), &w.id).unwrap();
    assert_eq!(on_disk.consecutive_errors, 0, "the refused poll wrote");
    assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn a_failed_file_delete_leaves_the_watch_registered() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = manager(&dir);
    let w = watch("stuck001", "https://x.test/s");
    mgr.watches.write().await.insert(
        w.id.clone(),
        super::store::Versioned {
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
    let store = Store::new(dir.path().to_owned());
    let hash_of = |bytes: &[u8]| crate::watch::diff::sha256_hex(bytes);
    let (first_hash, second_hash, orphan_hash) = (
        hash_of(b"page one"),
        hash_of(b"page two"),
        hash_of(b"orphan"),
    );
    let mut first = watch("first001", "https://x.test/1");
    first.snapshots = vec![snapshot(&first_hash)];
    store.put(&first);
    store.put_body(&first_hash, b"page one");
    store.put_body(&orphan_hash, b"orphan");
    let a = manager(&dir);

    // Another manager (or process) registers a watch after `a` loaded its table.
    let mut second = watch("secnd001", "https://x.test/2");
    second.snapshots = vec![snapshot(&second_hash)];
    store.put(&second);
    store.put_body(&second_hash, b"page two");

    a.remove(&first.id).await.unwrap();

    assert!(
        storage::load_snapshot_body(&snaps, &second_hash).is_some(),
        "the remove deleted a body the other watch still names"
    );
    assert!(
        storage::load_snapshot_body(&snaps, &first_hash).is_none(),
        "the removed watch's own body stays"
    );
    assert!(
        storage::load_snapshot_body(&snaps, &orphan_hash).is_none(),
        "an orphan body stays"
    );
}
