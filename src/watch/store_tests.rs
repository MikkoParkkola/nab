// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Offline tests of the store: one writer, a version token, one collector.

use super::*;
use crate::watch::types::{WatchOptions, WatchSnapshot};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use time::OffsetDateTime;

fn hash(bytes: &[u8]) -> String {
    let mut text = String::new();
    for byte in Sha256::digest(bytes) {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn watch(id: &str, bodies: &[&[u8]]) -> Watch {
    Watch {
        id: id.into(),
        url: format!("https://{id}.example/"),
        selector: None,
        interval_secs: 3600,
        created_at: OffsetDateTime::now_utc(),
        last_check_at: None,
        last_change_at: None,
        last_etag: None,
        last_last_modified: None,
        snapshots: bodies
            .iter()
            .map(|body| WatchSnapshot {
                sha256: hash(body),
                captured_at: OffsetDateTime::now_utc(),
                size: body.len(),
            })
            .collect(),
        consecutive_errors: 0,
        options: WatchOptions::default(),
    }
}

fn budget() -> Budget {
    Budget::new(Duration::from_millis(300))
}

fn store() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Store::new(dir.path().to_path_buf()), dir)
}

#[test]
fn create_stores_the_watch_with_a_version_and_never_replaces() {
    let (store, _dir) = store();
    let mut txn = store.begin(&mut budget()).expect("lock");
    let made = txn.create(&watch("aaaa0001", &[]), None).expect("creates");
    assert!(!made.is_empty(), "a fresh token");
    assert!(
        txn.create(&watch("aaaa0001", &[]), None).is_err(),
        "an existing id is never replaced"
    );
    assert_eq!(txn.watches().unwrap().len(), 1);
}

#[test]
fn a_commit_from_the_current_version_saves_and_changes_the_version() {
    let (store, _dir) = store();
    let mut txn = store.begin(&mut budget()).unwrap();
    let mut next = watch("aaaa0002", &[]);
    let made = txn.create(&next, None).unwrap();
    next.consecutive_errors = 3;
    let Commit::Saved(saved) = txn.commit(&made, &next, None).unwrap() else {
        panic!("expected a save");
    };
    assert_eq!(txn.watches().unwrap()[0].watch.consecutive_errors, 3);
    assert_ne!(saved, made, "every commit draws a new token");
    assert_eq!(txn.watches().unwrap()[0].version, saved);
}

#[test]
fn a_commit_from_a_stale_version_is_dropped() {
    let (store, _dir) = store();
    let mut txn = store.begin(&mut budget()).unwrap();
    let w = watch("aaaa0003", &[]);
    let made = txn.create(&w, None).unwrap();
    txn.commit(&made, &w, None).unwrap();
    let late = txn.commit(&made, &w, None).unwrap();
    assert!(
        matches!(late, Commit::Dropped),
        "the late poll started from an old version"
    );
}

#[test]
fn a_commit_for_a_deleted_watch_recreates_nothing() {
    let (store, _dir) = store();
    let mut txn = store.begin(&mut budget()).unwrap();
    let w = watch("aaaa0004", &[]);
    let made = txn.create(&w, None).unwrap();
    txn.delete("aaaa0004").unwrap();
    assert!(matches!(
        txn.commit(&made, &w, None).unwrap(),
        Commit::Dropped
    ));
    assert!(txn.watches().unwrap().is_empty(), "no file came back");
}

#[test]
fn a_watch_deleted_and_recreated_under_the_same_id_has_a_new_version() {
    let (store, _dir) = store();
    let mut txn = store.begin(&mut budget()).unwrap();
    let w = watch("aaaa0005", &[]);
    let old = txn.create(&w, None).unwrap();
    txn.delete("aaaa0005").unwrap();
    let replacement = txn.create(&w, None).unwrap();
    assert_ne!(old, replacement, "a counter would repeat here");
    assert!(matches!(
        txn.commit(&old, &w, None).unwrap(),
        Commit::Dropped
    ));
}

#[test]
fn fresh_id_redraws_while_the_id_is_taken_on_disk_or_in_the_table() {
    let (store, _dir) = store();
    let mut txn = store.begin(&mut budget()).unwrap();
    txn.create(&watch("bbbb0001", &[]), None).unwrap();
    let mut draws = ["bbbb0001", "bbbb0002", "bbbb0003"].into_iter();
    let id = txn
        .fresh_id(|| draws.next().unwrap().to_string(), |id| id == "bbbb0002")
        .unwrap();
    assert_eq!(id, "bbbb0003");
}

#[test]
fn an_id_source_that_only_draws_taken_ids_is_an_error() {
    let (store, _dir) = store();
    let mut txn = store.begin(&mut budget()).unwrap();
    txn.create(&watch("bbbb0009", &[]), None).unwrap();
    let error = txn
        .fresh_id(|| "bbbb0009".to_string(), |_| false)
        .expect_err("no free id");
    assert!(error.to_string().contains("free watch id"), "{error}");
    // An id taken only in the table is refused too, not returned unchecked.
    assert!(txn.fresh_id(|| "bbbb0010".to_string(), |_| true).is_err());
}

#[test]
fn a_body_that_does_not_match_its_name_is_rewritten() {
    let (store, dir) = store();
    let body = b"the real page";
    let name = hash(body);
    std::fs::create_dir_all(store.snapshot_dir()).unwrap();
    std::fs::write(store.snapshot_dir().join(&name), b"trunc").unwrap();
    let mut txn = store.begin(&mut budget()).unwrap();
    txn.write_body(&name, body).unwrap();
    drop(txn);
    assert_eq!(
        std::fs::read(store.snapshot_dir().join(&name)).unwrap(),
        body
    );
    let read = store.begin_shared(&mut budget()).unwrap();
    assert_eq!(read.body(&name), Body::Found(body.to_vec()));
    assert_eq!(read.body("0000"), Body::Missing);
    drop(dir);
}

#[test]
fn a_corrupt_body_reads_as_corrupt_and_a_missing_one_as_missing() {
    let (store, _dir) = store();
    let name = hash(b"page");
    std::fs::create_dir_all(store.snapshot_dir()).unwrap();
    std::fs::write(store.snapshot_dir().join(&name), b"damaged").unwrap();
    let read = store.begin_shared(&mut budget()).unwrap();
    assert_eq!(read.body(&name), Body::Corrupt);
    assert_eq!(read.body(&hash(b"other")), Body::Missing);
}

#[test]
fn collection_deletes_only_unreferenced_bodies() {
    let (store, _dir) = store();
    let mut txn = store.begin(&mut budget()).unwrap();
    let kept: &[u8] = b"kept";
    let orphan: &[u8] = b"orphan";
    txn.create(&watch("cccc0001", &[kept]), Some((&hash(kept), kept)))
        .unwrap();
    txn.write_body(&hash(orphan), orphan).unwrap();
    assert_eq!(txn.collect().unwrap(), 1);
    drop(txn);
    assert!(store.snapshot_dir().join(hash(kept)).is_file());
    assert!(!store.snapshot_dir().join(hash(orphan)).exists());
}

#[test]
fn collection_deletes_nothing_when_a_watch_file_cannot_be_read() {
    let (store, dir) = store();
    let mut txn = store.begin(&mut budget()).unwrap();
    let orphan: &[u8] = b"orphan";
    txn.write_body(&hash(orphan), orphan).unwrap();
    std::fs::write(dir.path().join("dddd0001.json"), b"{ not json").unwrap();
    let error = txn.collect().expect_err("an untrusted scan");
    assert!(
        error.to_string().contains("dddd0001.json"),
        "names the file: {error}"
    );
    drop(txn);
    assert!(
        store.snapshot_dir().join(hash(orphan)).is_file(),
        "nothing was deleted"
    );
}

#[test]
fn a_file_written_before_the_token_existed_loads_with_an_empty_version() {
    let (store, dir) = store();
    let old = watch("eeee0001", &[]);
    std::fs::write(
        dir.path().join("eeee0001.json"),
        serde_json::to_vec(&old).unwrap(),
    )
    .unwrap();
    let loaded = store
        .begin_shared(&mut budget())
        .unwrap()
        .watches()
        .unwrap()
        .remove(0);
    assert_eq!(loaded.watch.url, old.url);
    assert_eq!(loaded.version, "", "no token yet");
}

#[test]
fn a_callers_stale_copy_does_not_take_the_newer_version() {
    let (store, _dir) = store();
    let mut txn = store.begin(&mut budget()).unwrap();
    let stale = watch("ffff0001", &[]);
    let first = txn.create(&stale, None).unwrap();
    let mut newer = stale.clone();
    newer.consecutive_errors = 2;
    let Commit::Saved(second) = txn.commit(&first, &newer, None).unwrap() else {
        panic!("expected a save");
    };
    drop(txn);

    let error = store
        .version_for(&stale)
        .expect_err("the copy differs from the file");
    assert!(error.to_string().contains("changed"), "{error}");
    assert_eq!(store.version_for(&newer).unwrap(), second);
}

#[test]
fn a_stored_watch_round_trips_through_the_readers() {
    let (store, dir) = store();
    let w = watch("gggg0001", &[]);
    store.put(&w);
    let loaded = super::super::storage::load_watch(dir.path(), &w.id).expect("loads");
    assert_eq!((loaded.id, loaded.url), (w.id.clone(), w.url.clone()));
    store.remove(&w.id);
    assert!(super::super::storage::load_watch(dir.path(), &w.id).is_none());
}

#[test]
fn the_base_loader_reads_every_stored_watch() {
    let (store, dir) = store();
    for i in 0..3 {
        store.put(&watch(&format!("gggg{i:04}"), &[]));
    }
    let all = super::super::storage::load_all_watches(dir.path());
    assert_eq!(all.len(), 3);
}

#[test]
fn the_same_body_written_twice_is_one_file() {
    let (store, _dir) = store();
    let body: &[u8] = b"identical content";
    store.put_body(&hash(body), body);
    store.put_body(&hash(body), body);
    let files = std::fs::read_dir(store.snapshot_dir()).unwrap().count();
    assert_eq!(files, 1);
}

#[test]
fn collection_counts_a_watch_file_whatever_the_case_of_its_extension() {
    let (store, dir) = store();
    let kept: &[u8] = b"kept by an upper-case file";
    let w = watch("hhhh0001", &[kept]);
    store.put(&w);
    store.put_body(&hash(kept), kept);
    std::fs::rename(
        dir.path().join("hhhh0001.json"),
        dir.path().join("hhhh0001.JSON"),
    )
    .unwrap();

    let mut txn = store.begin(&mut budget()).unwrap();
    txn.collect().unwrap();
    drop(txn);

    assert!(
        store.snapshot_dir().join(hash(kept)).is_file(),
        "the body of a watch in a .JSON file was collected"
    );
}

#[cfg(unix)]
#[test]
fn collection_stops_when_a_watch_entry_cannot_be_read() {
    let (store, dir) = store();
    let orphan: &[u8] = b"orphan";
    store.put_body(&hash(orphan), orphan);
    // A watch file whose target is not there (yet).
    std::os::unix::fs::symlink(dir.path().join("nowhere"), dir.path().join("iiii0001.json"))
        .unwrap();

    let mut txn = store.begin(&mut budget()).unwrap();
    let error = txn.collect().expect_err("an untrusted scan");
    drop(txn);

    assert!(error.to_string().contains("iiii0001.json"), "{error}");
    assert!(store.snapshot_dir().join(hash(orphan)).is_file());
}

#[test]
fn a_store_keeps_its_bodies_in_the_one_snapshot_folder_of_its_watch_folder() {
    let (store, dir) = store();
    let body: &[u8] = b"kept in the one folder";
    store.put_body(&hash(body), body);

    assert_eq!(store.snapshot_dir(), dir.path().join("snapshots"));
    assert!(dir.path().join("snapshots").join(hash(body)).is_file());
}

#[test]
fn collection_removes_old_temp_files_and_keeps_fresh_ones() {
    let (store, dir) = store();
    std::fs::create_dir_all(store.snapshot_dir()).unwrap();
    let token = "0123456789abcdef0123456789abcdef";
    let old_watch = dir.path().join(format!(".nab-store-stage-{token}.tmp"));
    let old_body = store
        .snapshot_dir()
        .join(format!(".nab-store-stage-{token}.tmp"));
    let fresh = dir
        .path()
        .join(".nab-store-stage-fedcba9876543210fedcba9876543210.tmp");
    // Files that merely look like temp files are not the store's to remove.
    let foreign = dir.path().join(format!("notes.{token}.tmp"));
    for path in [&old_watch, &old_body, &fresh, &foreign] {
        std::fs::write(path, b"half a write").unwrap();
    }
    let long_ago = std::time::SystemTime::now() - Duration::from_hours(2);
    for path in [&old_watch, &old_body, &foreign] {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(long_ago).unwrap();
    }

    let mut txn = store.begin(&mut budget()).unwrap();
    assert_eq!(txn.collect().unwrap(), 2);
    drop(txn);

    assert!(
        !old_watch.exists() && !old_body.exists(),
        "old staging files stay"
    );
    assert!(fresh.exists(), "a recent staging file may be a live write");
    assert!(
        foreign.exists(),
        "a file that is not the store's was removed"
    );
}

#[test]
fn collection_reports_a_snapshot_folder_it_cannot_list() {
    let (store, dir) = store();
    std::fs::write(dir.path().join("snapshots"), b"a file, not a folder").unwrap();
    let mut txn = store.begin(&mut budget()).unwrap();
    let error = txn.collect().expect_err("not a folder");
    assert!(error.to_string().contains("list"), "{error}");
}

/// The watch's file is whatever the folder holds (`<id>.json` in any case of
/// the extension): commit, replace and delete act on that file and never on a
/// rebuilt lower-case name.
#[test]
fn writes_and_deletes_act_on_the_file_the_folder_holds() {
    let (store, dir) = store();
    let w = watch("kkkk0001", &[]);
    let version = store.put(&w);
    std::fs::rename(
        dir.path().join("kkkk0001.json"),
        dir.path().join("kkkk0001.JSON"),
    )
    .unwrap();

    let mut txn = store.begin(&mut budget()).unwrap();
    let mut next = w.clone();
    next.consecutive_errors = 4;
    let Commit::Saved(_) = txn.commit(&version, &next, None).unwrap() else {
        panic!("the commit of a .JSON file was dropped");
    };
    let names = |dir: &std::path::Path| -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| super::is_watch_file(std::path::Path::new(n)))
            .collect();
        names.sort();
        names
    };
    assert_eq!(
        names(dir.path()),
        ["kkkk0001.JSON"],
        "a second file appeared"
    );
    assert_eq!(txn.watches().unwrap()[0].watch.consecutive_errors, 4);

    assert!(txn.delete("kkkk0001").unwrap(), "the file was there");
    assert!(
        names(dir.path()).is_empty(),
        "the .JSON file was not deleted"
    );
    assert!(!txn.delete("kkkk0001").unwrap(), "only NotFound is absence");
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
#[test]
fn two_files_for_one_watch_that_differ_only_by_extension_case_are_an_error() {
    let (store, dir) = store();
    let w = watch("kkkk0002", &[]);
    store.put(&w);
    std::fs::copy(
        dir.path().join("kkkk0002.json"),
        dir.path().join("kkkk0002.JSON"),
    )
    .unwrap();

    let mut txn = store.begin(&mut budget()).unwrap();
    let error = txn.watches().expect_err("an ambiguous watch");
    assert!(error.to_string().contains("kkkk0002"), "{error}");
    assert!(txn.collect().is_err(), "collection must not run past it");
}

#[test]
fn a_second_writer_waits_then_fails_busy_after_the_budget() {
    let (store, dir) = store();
    let held = store.begin(&mut budget()).unwrap();
    let other = Store::new(dir.path().to_path_buf());
    let started = std::time::Instant::now();
    let result = other.begin(&mut Budget::new(Duration::from_millis(150)));
    assert!(result.is_err(), "the lock is held");
    assert!(
        result.err().unwrap().to_string().contains("busy"),
        "the error says the store is busy"
    );
    assert!(started.elapsed() >= Duration::from_millis(100), "it waited");
    drop(held);
    assert!(other.begin(&mut budget()).is_ok(), "free once released");
}

#[test]
fn the_budget_is_spent_once_per_batch_not_once_per_item() {
    let (store, dir) = store();
    let _held = store.begin(&mut budget()).unwrap();
    let other = Store::new(dir.path().to_path_buf());
    let mut shared = Budget::new(Duration::from_millis(200));
    let started = std::time::Instant::now();
    for _ in 0..8 {
        assert!(other.begin(&mut shared).is_err());
    }
    assert!(
        started.elapsed() < Duration::from_millis(800),
        "eight items behind one held lock cost about one budget, not eight"
    );
}
