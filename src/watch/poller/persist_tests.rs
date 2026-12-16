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

fn changed(w: Watch, storage: &Path, snapshots: &Path) -> PollResult {
    let body = bytes::Bytes::from_static(b"new page text");
    handle_body(w, &body, None, None, storage, snapshots)
}

fn snapshot_files(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, Iterator::count)
}

/// RED: fails on main (each handler saves the watch file itself, and the
/// changed-page handler saves the snapshot body too).
#[test]
fn no_handler_writes_to_disk() {
    let url = "https://x.test/p";
    let mut offenders = Vec::new();
    for case in 0..5_u8 {
        let storage_dir = tempfile::tempdir().unwrap();
        let snapshot_dir = tempfile::tempdir().unwrap();
        let (s, p) = (storage_dir.path(), snapshot_dir.path());
        let w = watch("nowrite01");
        let name = match case {
            0 => {
                let _ = handle_not_modified(w.clone(), s);
                "not modified"
            }
            1 => {
                let _ = handle_backoff(w.clone(), 429, s);
                "back-off"
            }
            2 => {
                let _ = handle_fetch_error(w.clone(), "boom".to_owned(), s);
                "fetch error"
            }
            3 => {
                let _ = handle_robots_skip(w.clone(), url, Reason::Disallowed, s);
                "robots skip"
            }
            _ => {
                let _ = changed(w.clone(), s, p);
                "changed page"
            }
        };
        if storage::load_watch(s, &w.id).is_some() || snapshot_files(p) > 0 {
            offenders.push(name);
        }
    }
    assert!(offenders.is_empty(), "wrote to disk: {offenders:?}");
}

/// RED: fails on main (the manager does not save; it relies on the handler).
#[tokio::test]
async fn the_manager_saves_the_result_of_a_registered_watch() {
    let (mgr, _dir) = manager();
    let w = watch("saved001");
    mgr.watches.write().await.insert(w.id.clone(), w.clone());
    // The handler gets a scratch directory, not the manager's.
    let scratch = tempfile::tempdir().unwrap();
    let result = handle_not_modified(w.clone(), scratch.path());
    mgr.apply_results(vec![result]).await;
    let saved = storage::load_watch(&mgr.storage_dir, &w.id);
    assert!(
        saved.is_some_and(|saved| saved.last_check_at.is_some()),
        "the manager did not save the checked watch"
    );
}

/// RED: fails on main (the changed-page handler writes the body, so a watch
/// removed during its poll leaves a snapshot file behind).
#[tokio::test]
async fn a_removed_watchs_result_leaves_nothing_on_disk() {
    let (mgr, _dir) = manager();
    let w = watch("gone0002");
    // Not in the table: it was removed while the poll ran.
    let result = changed(w.clone(), &mgr.storage_dir, &mgr.snapshot_dir);
    mgr.apply_results(vec![result]).await;
    let table_len = mgr.list().await.len();
    let file_left = storage::load_watch(&mgr.storage_dir, &w.id).is_some();
    let snapshots_left = snapshot_files(&mgr.snapshot_dir);
    assert_eq!(
        (table_len, file_left, snapshots_left),
        (0, false, 0),
        "table size, watch file left, snapshot files left"
    );
}
