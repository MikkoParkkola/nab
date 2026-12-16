//! The watch store's one writer: every mutation of the watch files and the
//! snapshot bodies goes through [`Txn`], an exclusive transaction on the store
//! lock (`<dir>/.store.lock`). Several managers and processes share one folder,
//! so the lock is an advisory OS file lock; the OS frees it if the holder dies.
//!
//! RED stub (MIK-11423): every method fails.

#![allow(dead_code)] // RED stub: the fix uses every item

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, bail};

use super::types::Watch;

/// Longest a batch waits for the store lock, in total.
pub(super) const LOCK_BUDGET: Duration = Duration::from_secs(5);

/// How much waiting for the store lock a batch may still spend. Only time spent
/// waiting is charged, never fetch time.
pub(super) struct Budget {
    left: Duration,
}

impl Budget {
    pub(super) fn new(limit: Duration) -> Self {
        Self { left: limit }
    }
}

/// The result of reading a stored body.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Body {
    Found(Vec<u8>),
    Missing,
    /// The file exists but its bytes do not hash to its name.
    Corrupt,
}

/// What a commit did.
#[derive(Debug)]
pub(super) enum Commit {
    /// Written; the watch as stored, with its new version.
    Saved(Watch),
    /// The watch was deleted or replaced since the poll started: nothing written.
    Dropped,
}

/// The store folder.
pub(super) struct Store {
    dir: PathBuf,
}

impl Store {
    pub(super) fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub(super) fn snapshot_dir(&self) -> PathBuf {
        self.dir.join("snapshots")
    }

    /// An exclusive transaction: the only way to write.
    pub(super) fn begin(&self, budget: &mut Budget) -> Result<Txn<'_>> {
        let _ = budget;
        bail!("not implemented")
    }

    /// A shared transaction: reads that must not race a deleter.
    pub(super) fn begin_shared(&self, budget: &mut Budget) -> Result<ReadTxn<'_>> {
        let _ = budget;
        bail!("not implemented")
    }
}

/// An exclusive transaction on one store.
pub(super) struct Txn<'a> {
    store: &'a Store,
}

impl Txn<'_> {
    /// A watch id no file and no table entry uses, drawn under the lock.
    pub(super) fn fresh_id(
        &self,
        mut draw: impl FnMut() -> String,
        in_table: impl Fn(&str) -> bool,
    ) -> String {
        let _ = (&mut draw, &in_table);
        String::new()
    }

    /// Write a new watch (and its first body); fails if `<id>.json` exists.
    pub(super) fn create(&mut self, watch: &Watch, body: Option<(&str, &[u8])>) -> Result<Watch> {
        let _ = (watch, body);
        bail!("not implemented")
    }

    /// Commit a poll that started from `start_version`.
    pub(super) fn commit(
        &mut self,
        start_version: &str,
        watch: &Watch,
        body: Option<(&str, &[u8])>,
    ) -> Result<Commit> {
        let _ = (start_version, watch, body);
        bail!("not implemented")
    }

    /// Delete a watch file.
    pub(super) fn delete(&mut self, id: &str) -> Result<()> {
        let _ = id;
        bail!("not implemented")
    }

    /// Every watch file, strictly: any unreadable or unparsable file is an error
    /// naming it.
    pub(super) fn watches(&self) -> Result<Vec<Watch>> {
        bail!("not implemented")
    }

    /// Delete the bodies no watch names, or nothing when the scan cannot be
    /// trusted. Returns how many were deleted.
    pub(super) fn collect(&mut self) -> Result<usize> {
        bail!("not implemented")
    }

    /// Store a body, replacing a stored file whose bytes do not match its name.
    pub(super) fn write_body(&mut self, hash: &str, bytes: &[u8]) -> Result<()> {
        let _ = (hash, bytes);
        bail!("not implemented")
    }
}

/// A shared transaction: reads only.
pub(super) struct ReadTxn<'a> {
    store: &'a Store,
}

impl ReadTxn<'_> {
    pub(super) fn watch(&self, id: &str) -> Option<Watch> {
        let _ = id;
        None
    }

    pub(super) fn body(&self, hash: &str) -> Body {
        let _ = hash;
        Body::Missing
    }
}

/// A fresh random version token: 16 random bytes as hex.
pub(super) fn new_version() -> String {
    String::new()
}

pub(super) fn watch_file(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
