//! JSON-file persistence for [`Watch`] metadata.
//!
//! Each watch is stored as `<storage_dir>/<id>.json`.
//! Snapshot body bytes are stored content-addressed at `<snapshot_dir>/<sha256>`.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::types::{Watch, WatchId, WatchSnapshot};

// ─── Watch persistence (read side) ────────────────────────────────────────────
//
// Every write goes through the locked store (`super::store`): one writer, one
// lock. What is left here reads, and the two helpers the store writes with.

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
        .filter(|e| {
            e.path()
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        })
        .filter_map(|e| {
            let bytes = fs::read(e.path()).ok()?;
            serde_json::from_slice(&bytes).ok()
        })
        .collect()
}

/// The file a watch is stored in.
pub(super) fn watch_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

// ─── Snapshot body storage (read side) ────────────────────────────────────────

/// Load snapshot body bytes from content-addressed storage.
pub fn load_snapshot_body(snapshot_dir: &Path, sha256: &str) -> Option<Vec<u8>> {
    fs::read(snapshot_dir.join(sha256)).ok()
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
    let tmp = path.with_extension(format!("{}.tmp", super::store::new_version()));
    let mut file = fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    file.write_all(data)
        .and_then(|()| file.sync_all())
        .with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::OffsetDateTime;

    // The write side lives in `store` and is tested in `store_tests`.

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
