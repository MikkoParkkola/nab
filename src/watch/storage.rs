// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! JSON-file persistence for [`Watch`] metadata.
//!
//! Each watch is stored as `<storage_dir>/<id>.json`.
//! Snapshot body bytes are stored content-addressed at `<snapshot_dir>/<sha256>`.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::types::{Watch, WatchId, WatchSnapshot};

// ─── Watch persistence ────────────────────────────────────────────────────────
//
// The store (`super::store`) is the one writer: one lock, one code path. The
// four public writers below are kept for library callers and deprecated.
// Nothing in this crate calls them (`#![deny(deprecated)]` on the watch module).

/// Persist a watch's metadata to `<dir>/<id>.json`.
///
/// Takes the store lock (`<dir>/.store.lock`), replaces whatever file is there
/// and gives it a fresh version, so a poll that started earlier is dropped
/// instead of overwriting it.
#[deprecated(
    since = "0.15.0",
    note = "use WatchManager::add; the store is the one writer"
)]
pub fn save_watch(dir: &Path, watch: &Watch) -> Result<()> {
    let store = super::store::Store::new(dir.to_path_buf());
    let mut budget = super::store::Budget::new(super::store::LOCK_BUDGET);
    store.begin(&mut budget)?.replace(watch)
}

/// Delete a watch file from `<dir>/<id>.json`.
///
/// Takes the store lock. Errors when there is no such file, as before.
#[deprecated(
    since = "0.15.0",
    note = "use WatchManager::remove; the store is the one writer"
)]
pub fn delete_watch(dir: &Path, id: &WatchId) -> Result<()> {
    let store = super::store::Store::new(dir.to_path_buf());
    let mut budget = super::store::Budget::new(super::store::LOCK_BUDGET);
    let mut txn = store.begin(&mut budget)?;
    if !txn.delete(id)? {
        anyhow::bail!(
            "remove watch file {}: not found",
            watch_path(dir, id).display()
        );
    }
    Ok(())
}

/// Load a watch from `<dir>/<id>.json`, returning `None` if it does not exist.
pub fn load_watch(dir: &Path, id: &WatchId) -> Option<Watch> {
    let bytes = fs::read(watch_path(dir, id)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Load all watches from `dir`, silently skipping corrupt files.
pub fn load_all_watches(dir: &Path) -> Vec<Watch> {
    let Ok(entries) = fs::read_dir(dir) else {
        return vec![];
    };
    entries
        .flatten()
        .filter(|e| is_watch_file(&e.path()))
        .filter_map(|e| {
            let bytes = fs::read(e.path()).ok()?;
            serde_json::from_slice(&bytes).ok()
        })
        .collect()
}

/// Whether `path` names a watch file: `<id>.json`, the extension in any case.
/// The one rule of the base loader and the store's scan.
pub(super) fn is_watch_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

/// The file a watch is stored in.
pub(super) fn watch_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

// ─── Snapshot body storage ────────────────────────────────────────────────────

/// Save body bytes to `<snapshot_dir>/<sha256>` (content-addressed, idempotent).
///
/// Does NOT take the store lock: the lock lives in the metadata folder, which
/// this signature does not carry, so a write here is not coordinated with a
/// manager's collection. Use the store (`WatchManager`, or `poll_one` /
/// `poll_batch`, which write bodies under the lock).
#[deprecated(
    since = "0.15.0",
    note = "not coordinated with the store lock; bodies are written by the store"
)]
pub fn save_snapshot_body(snapshot_dir: &Path, sha256: &str, body: &[u8]) -> Result<()> {
    fs::create_dir_all(snapshot_dir)
        .with_context(|| format!("create snapshot dir {}", snapshot_dir.display()))?;
    let path = snapshot_dir.join(sha256);
    if path.exists() {
        // Deduplicated — identical content already stored.
        return Ok(());
    }
    atomic_write(&path, body)
}

/// Load snapshot body bytes from content-addressed storage.
pub fn load_snapshot_body(snapshot_dir: &Path, sha256: &str) -> Option<Vec<u8>> {
    fs::read(snapshot_dir.join(sha256)).ok()
}

/// Garbage-collect snapshot files that are no longer referenced by any watch.
///
/// Does NOT take the store lock and trusts the caller's `referenced` set: with
/// a set that is out of date it deletes a body a newer watch references. Use
/// the store's collection (run by `WatchManager::remove`), which takes its
/// references from a scan of the watch files under the lock.
#[deprecated(
    since = "0.15.0",
    note = "trusts the caller's set and skips the store lock; the store collects"
)]
pub fn gc_snapshots<S: std::hash::BuildHasher>(
    snapshot_dir: &Path,
    referenced: &HashSet<String, S>,
) {
    let Ok(entries) = fs::read_dir(snapshot_dir) else {
        return;
    };
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str()
            && !referenced.contains(name)
        {
            let _ = fs::remove_file(entry.path()); // best-effort
        }
    }
}

/// Prune snapshot metadata on a watch to at most `max` entries (newest retained).
/// Returns the SHA-256 hashes that were removed.
pub fn prune_snapshots(snapshots: &mut Vec<WatchSnapshot>, max: usize) -> Vec<String> {
    if snapshots.len() <= max {
        return vec![];
    }
    // Sort newest-first so we can drain the tail.
    snapshots.sort_by_key(|s| std::cmp::Reverse(s.captured_at));
    let removed: Vec<String> = snapshots.drain(max..).map(|s| s.sha256).collect();
    removed
}

// ─── Atomic write ─────────────────────────────────────────────────────────────

/// Write a file whole: a uniquely named temp file in the same folder, synced,
/// then renamed over `path`. The store's only way of writing.
pub(super) fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let tmp = path.with_file_name(staging_name());
    let mut file = fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    file.write_all(data)
        .and_then(|()| file.sync_all())
        .with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))
}

/// Prefix of the store's staging files, reserved for them.
const STAGING_PREFIX: &str = ".nab-store-stage-";

/// A fresh staging file name: reserved prefix, random token, `.tmp`.
fn staging_name() -> String {
    format!("{STAGING_PREFIX}{}.tmp", super::store::new_version())
}

/// Whether `name` is a staging file of [`atomic_write`]; collection removes
/// no other name.
pub(super) fn is_staging_name(name: &str) -> bool {
    name.strip_prefix(STAGING_PREFIX)
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .is_some_and(|token| token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::OffsetDateTime;

    // The write side lives in `store` and is tested in `store_tests`.

    use crate::watch::store::{Budget, Store};
    use crate::watch::types::WatchOptions;
    use std::time::Duration;

    fn make_watch(id: &str) -> Watch {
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
            snapshots: vec![],
            consecutive_errors: 0,
            options: WatchOptions::default(),
        }
    }

    /// Run `op` while another thread holds the store lock of `dir`, which it
    /// keeps until told to let go (no fixed hold time). `op` must not finish
    /// while the lock is held and must finish once it is released.
    fn must_wait_for_the_lock(dir: &Path, op: impl FnOnce() + Send + 'static) {
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder_dir = dir.to_path_buf();
        let holder = std::thread::spawn(move || {
            let store = Store::new(holder_dir);
            let _txn = store
                .begin(&mut Budget::new(Duration::from_secs(5)))
                .unwrap();
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(20));
        });
        held_rx.recv_timeout(Duration::from_secs(10)).unwrap();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            op();
            let _ = done_tx.send(());
        });
        assert!(
            done_rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "it finished while the lock was held"
        );
        release_tx.send(()).unwrap();
        done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("it never finished after the lock was released");
        worker.join().unwrap();
        holder.join().unwrap();
    }

    #[test]
    #[allow(deprecated)]
    fn the_deprecated_save_watch_waits_for_the_store_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        must_wait_for_the_lock(dir.path(), move || {
            save_watch(&path, &make_watch("wrap0001")).unwrap();
        });
        assert!(load_watch(dir.path(), &"wrap0001".to_owned()).is_some());
    }

    #[test]
    #[allow(deprecated)]
    fn the_deprecated_delete_watch_waits_for_the_store_lock() {
        let dir = tempfile::tempdir().unwrap();
        Store::new(dir.path().to_path_buf()).put(&make_watch("wrap0002"));
        let path = dir.path().to_path_buf();
        must_wait_for_the_lock(dir.path(), move || {
            delete_watch(&path, &"wrap0002".to_owned()).unwrap();
        });
        assert!(load_watch(dir.path(), &"wrap0002".to_owned()).is_none());
        // A missing file is still an error, as before.
        assert!(delete_watch(dir.path(), &"wrap0002".to_owned()).is_err());
    }

    #[test]
    fn prune_snapshots_keeps_newest() {
        // GIVEN
        let mut snaps: Vec<WatchSnapshot> = (0..5u64)
            .map(|i| WatchSnapshot {
                sha256: format!("hash{i}"),
                captured_at: OffsetDateTime::from_unix_timestamp(i as i64).unwrap(),
                size: 100,
            })
            .collect();
        // WHEN
        let removed = prune_snapshots(&mut snaps, 3);
        // THEN: 3 retained, 2 removed
        assert_eq!(snaps.len(), 3);
        assert_eq!(removed.len(), 2);
        // Newest (ts=4,3,2) retained
        assert!(snaps.iter().any(|s| s.sha256 == "hash4"));
    }
}
