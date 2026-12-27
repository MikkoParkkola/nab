// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The watch store's one writer: every mutation of the watch files and the
//! snapshot bodies goes through [`Txn`], an exclusive transaction on the store
//! lock (`<dir>/.store.lock`). Several managers and processes share one folder,
//! so the lock is an advisory OS file lock; the OS frees it if the holder dies.
//!
//! Limits: no power-loss durability (directory entries are not synced), and a
//! snapshot folder shared with a different metadata root is not protected.

use std::collections::HashSet;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};

use super::storage::{atomic_write, is_watch_file, watch_path};
use super::types::Watch;

/// Longest a batch waits for the store lock, in total.
pub(super) const LOCK_BUDGET: Duration = Duration::from_secs(5);

/// How often a waiting writer looks at the lock again.
const LOCK_POLL: Duration = Duration::from_millis(10);

/// How much waiting for the store lock a batch may still spend. Only time spent
/// waiting is charged, never fetch time.
#[derive(Clone, Copy)]
pub(super) struct Budget {
    left: Duration,
}

impl Budget {
    pub(super) fn new(limit: Duration) -> Self {
        Self { left: limit }
    }
}

/// Run a store job on a blocking worker, so lock retries and disk I/O never
/// occupy an async worker thread. The one way the async code calls the store.
pub(super) async fn blocking<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::task::spawn_blocking(job).await {
        Ok(value) => value,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => panic!("a store job was cancelled: {error}"),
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
    /// Written; the version token the file now carries.
    Saved(String),
    /// The watch was deleted or replaced since the poll started: nothing written.
    Dropped,
}

/// The store folder; its snapshot bodies live in `<dir>/snapshots`, the one
/// snapshot folder of a watch folder.
#[derive(Clone)]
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

    /// Every readable watch file with its token, for a manager's start. A
    /// file that cannot be read or parsed is skipped; the strict scan under
    /// the lock names it when it matters.
    pub(super) fn load_readable(&self) -> Vec<Versioned> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| is_watch_file(path))
            .filter_map(|path| read_watch(&path).ok().flatten())
            .collect()
    }

    /// The token of `watch`'s file, when the file still holds exactly `watch`.
    /// One read gives both, so a caller's stale copy never takes a newer token.
    /// Read without the lock: a caller that starts a poll notes the token, and
    /// the commit later compares it under the lock.
    pub(super) fn version_for(&self, watch: &Watch) -> Result<String> {
        let stored = match watch_file_of(&self.dir, &watch.id)? {
            Some(path) => read_watch(&path)?,
            None => None,
        };
        let Some(stored) = stored else {
            bail!("watch '{}' is not in the store (removed?)", watch.id);
        };
        let same = serde_json::to_value(&stored.watch)? == serde_json::to_value(watch)?;
        if !same {
            bail!("watch '{}' changed since it was read", watch.id);
        }
        Ok(stored.version)
    }

    /// Take the lock, waiting at most what `budget` has left. Once the budget is
    /// spent every call makes one immediate attempt and then fails, so a batch
    /// behind one stuck holder pays for one wait, not one per item.
    fn lock(&self, budget: &mut Budget, exclusive: bool) -> Result<File> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("create watch storage dir {}", self.dir.display()))?;
        let path = self.dir.join(".store.lock");
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        let attempt = |file: &File| -> Result<bool> {
            let result = if exclusive {
                file.try_lock()
            } else {
                file.try_lock_shared()
            };
            match result {
                Ok(()) => Ok(true),
                Err(TryLockError::WouldBlock) => Ok(false),
                Err(TryLockError::Error(error)) => {
                    Err(error).with_context(|| format!("lock {}", path.display()))
                }
            }
        };
        if attempt(&file)? {
            return Ok(file);
        }
        let started = Instant::now();
        let allowance = budget.left;
        while !budget.left.is_zero() {
            std::thread::sleep(LOCK_POLL.min(budget.left));
            budget.left = allowance.saturating_sub(started.elapsed());
            if attempt(&file)? {
                return Ok(file);
            }
        }
        bail!("the watch store is busy (locked by another process or manager)")
    }

    /// An exclusive transaction: the only way to write.
    pub(super) fn begin(&self, budget: &mut Budget) -> Result<Txn<'_>> {
        let lock = self.lock(budget, true)?;
        Ok(Txn {
            store: self,
            _lock: lock,
        })
    }

    /// A shared transaction: reads that must not race a deleter.
    pub(super) fn begin_shared(&self, budget: &mut Budget) -> Result<ReadTxn<'_>> {
        let lock = self.lock(budget, false)?;
        Ok(ReadTxn {
            store: self,
            _lock: lock,
        })
    }
}

/// An exclusive transaction on one store.
pub(super) struct Txn<'a> {
    store: &'a Store,
    _lock: File,
}

impl Txn<'_> {
    /// A watch id no file and no table entry uses, drawn under the lock. An id
    /// source that keeps drawing taken ids is an error, never an id that was
    /// not checked.
    pub(super) fn fresh_id(
        &self,
        mut draw: impl FnMut() -> String,
        in_table: impl Fn(&str) -> bool,
    ) -> Result<String> {
        // A real collision is rare (4 random bytes); the cap only guards a
        // broken id source from looping for ever.
        for _ in 0..1000 {
            let id = draw();
            if !in_table(&id) && watch_file_of(&self.store.dir, &id)?.is_none() {
                return Ok(id);
            }
        }
        bail!("could not draw a free watch id")
    }

    /// Write a new watch (and its first body); fails if a file for the id
    /// exists in any case of the extension. Returns the version token the file
    /// now carries.
    pub(super) fn create(&mut self, watch: &Watch, body: Option<(&str, &[u8])>) -> Result<String> {
        if watch_file_of(&self.store.dir, &watch.id)?.is_some() {
            bail!(
                "watch id '{}' already exists; refusing to replace it",
                watch.id
            );
        }
        if let Some((hash, bytes)) = body {
            self.write_body(hash, bytes)
                .context("save the first snapshot")?;
        }
        Self::save(&watch_path(&self.store.dir, &watch.id), watch)
    }

    /// Write `watch` whatever is there (the deprecated `storage::save_watch`
    /// keeps its replace-anything meaning), into the file the folder holds for
    /// it; the file gets a fresh token.
    pub(super) fn replace(&mut self, watch: &Watch) -> Result<()> {
        let path = match watch_file_of(&self.store.dir, &watch.id)? {
            Some(path) => path,
            None => watch_path(&self.store.dir, &watch.id),
        };
        Self::save(&path, watch).map(|_| ())
    }

    /// Write a watch file under a fresh version: serialize, then staging file,
    /// sync, rename over `path`. Returns the version.
    fn save(path: &Path, watch: &Watch) -> Result<String> {
        let version = new_version();
        let bytes = serde_json::to_vec_pretty(&StoredRef {
            version: &version,
            watch,
        })
        .context("serialize watch")?;
        atomic_write(path, &bytes)?;
        Ok(version)
    }

    /// Commit a poll that started from `start_version`, into the file the
    /// folder holds for the watch.
    pub(super) fn commit(
        &mut self,
        start_version: &str,
        watch: &Watch,
        body: Option<(&str, &[u8])>,
    ) -> Result<Commit> {
        let Some(path) = watch_file_of(&self.store.dir, &watch.id)? else {
            return Ok(Commit::Dropped);
        };
        let Some(stored) = read_watch(&path)? else {
            return Ok(Commit::Dropped);
        };
        if stored.version != start_version {
            return Ok(Commit::Dropped);
        }
        if let Some((hash, bytes)) = body {
            self.write_body(hash, bytes)
                .context("save the snapshot body")?;
        }
        Ok(Commit::Saved(
            Self::save(&path, watch).context("save the watch")?,
        ))
    }

    /// Delete a watch file, whatever the case of its extension. `true` when
    /// the file was there; only `NotFound` means it was not, any other failure is
    /// an error.
    pub(super) fn delete(&mut self, id: &str) -> Result<bool> {
        let Some(path) = watch_file_of(&self.store.dir, id)? else {
            return Ok(false);
        };
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).with_context(|| format!("delete {}", path.display())),
        }
    }

    /// Every watch file, strictly: any unreadable or unparsable file is an error
    /// naming it.
    pub(super) fn watches(&self) -> Result<Vec<Versioned>> {
        list_watches(&self.store.dir)
    }

    /// Delete the bodies no watch names, and temp files an interrupted write
    /// left behind, or nothing when the scan cannot be trusted. A folder that
    /// is not there is empty; any other listing or delete failure is an error.
    /// Returns how many files were deleted.
    pub(super) fn collect(&mut self) -> Result<usize> {
        let named: HashSet<String> = self
            .watches()?
            .into_iter()
            .flat_map(|v| v.watch.snapshots.into_iter().map(|s| s.sha256))
            .collect();
        let snapshots = self.store.snapshot_dir();
        let mut removed = remove_files(&snapshots, Duration::ZERO, |name| {
            is_body_name(name) && !named.contains(name)
        })?;
        removed += remove_files(&snapshots, TEMP_AGE, is_temp_name)?;
        removed += remove_files(&self.store.dir, TEMP_AGE, is_temp_name)?;
        Ok(removed)
    }

    /// Store a body, replacing a stored file whose bytes do not match its name.
    pub(super) fn write_body(&mut self, hash: &str, bytes: &[u8]) -> Result<()> {
        let dir = self.store.snapshot_dir();
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("create snapshot dir {}", dir.display()))?;
        let path = dir.join(hash);
        if matches!(read_body(&path), Body::Found(_)) {
            return Ok(());
        }
        atomic_write(&path, bytes)
    }
}

/// A shared transaction: reads only.
pub(super) struct ReadTxn<'a> {
    store: &'a Store,
    _lock: File,
}

impl ReadTxn<'_> {
    /// Every watch file, strictly (see [`Txn::watches`]).
    pub(super) fn watches(&self) -> Result<Vec<Versioned>> {
        list_watches(&self.store.dir)
    }

    pub(super) fn body(&self, hash: &str) -> Body {
        read_body(&self.store.snapshot_dir().join(hash))
    }
}

/// A watch with the version token of the file it was read from or written to:
/// the two are only ever set and replaced together.
#[derive(Clone, Debug)]
pub(super) struct Versioned {
    pub(super) watch: Watch,
    pub(super) version: String,
}

/// The on-disk form: the watch's own fields plus the token. Files written
/// without a token load with an empty one; `Watch` itself is unchanged.
#[derive(serde::Deserialize)]
struct StoredWatch {
    #[serde(default)]
    version: String,
    #[serde(flatten)]
    watch: Watch,
}

#[derive(serde::Serialize)]
struct StoredRef<'a> {
    version: &'a str,
    #[serde(flatten)]
    watch: &'a Watch,
}

/// A fresh random version token: 128 random bits as hex.
pub(super) fn new_version() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// How old a staging file must be before collection removes it: far longer
/// than any write, so a writer's live staging file is never touched.
const TEMP_AGE: Duration = Duration::from_hours(1);

/// A staging file of [`atomic_write`], by its reserved name (see
/// `storage::staging_name`): the collector removes nothing else.
fn is_temp_name(name: &str) -> bool {
    super::storage::is_staging_name(name)
}

/// Delete the files in `dir` that `wanted` accepts and that are at least
/// `older_than` old (zero: any age). A folder that is not there is empty; any
/// other listing or delete failure is an error. Returns how many went.
fn remove_files(dir: &Path, older_than: Duration, wanted: impl Fn(&str) -> bool) -> Result<usize> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e).with_context(|| format!("list {}", dir.display())),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry.with_context(|| format!("list {}", dir.display()))?;
        if !wanted(&entry.file_name().to_string_lossy()) {
            continue;
        }
        if !older_than.is_zero() {
            let age = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok());
            if age.is_none_or(|age| age < older_than) {
                continue;
            }
        }
        std::fs::remove_file(entry.path())
            .with_context(|| format!("collect {}", entry.path().display()))?;
        removed += 1;
    }
    Ok(removed)
}

/// A body file name is the 64-hex SHA-256 of its bytes.
fn is_body_name(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The stored body under `hash` in `snapshot_dir`, checked against its name.
/// Read without the lock: a poll uses it only to notice a fault, and the
/// repair itself is written under the lock.
pub(super) fn body_state(snapshot_dir: &Path, hash: &str) -> Body {
    read_body(&snapshot_dir.join(hash))
}

/// Read a body and check its bytes against the hash in its name.
fn read_body(path: &Path) -> Body {
    let Ok(bytes) = std::fs::read(path) else {
        return Body::Missing;
    };
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if super::diff::sha256_hex(&bytes) == name {
        Body::Found(bytes)
    } else {
        Body::Corrupt
    }
}

/// Read one watch file: `None` when absent, an error naming it when unreadable.
/// A file without a token (written before the store existed) has version "".
fn read_watch(path: &Path) -> Result<Option<Versioned>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let stored: StoredWatch =
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
    Ok(Some(Versioned {
        watch: stored.watch,
        version: stored.version,
    }))
}

/// The watch files of `dir` with their paths, in any order. Two files with
/// the same stem (they differ only by the case of the extension) are an error
/// naming the watch: which one is the watch is not decided by guessing.
fn watch_paths(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("list {}", dir.display())),
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let path = entry
            .with_context(|| format!("list {}", dir.display()))?
            .path();
        if !is_watch_file(&path) {
            continue;
        }
        if let Some(twin) = paths
            .iter()
            .find(|have| have.file_stem() == path.file_stem())
        {
            bail!(
                "two files for watch '{}' differ only by extension case: {} and {}",
                path.file_stem().unwrap_or_default().to_string_lossy(),
                twin.display(),
                path.display()
            );
        }
        paths.push(path);
    }
    Ok(paths)
}

/// The file of watch `id`, whatever the case of its extension, or `None`.
fn watch_file_of(dir: &Path, id: &str) -> Result<Option<PathBuf>> {
    Ok(watch_paths(dir)?
        .into_iter()
        .find(|path| path.file_stem().is_some_and(|stem| stem == id)))
}

/// Every watch file in `dir`, strictly.
fn list_watches(dir: &Path) -> Result<Vec<Versioned>> {
    let mut out = Vec::new();
    for path in watch_paths(dir)? {
        // Under the lock nothing else writes, so a listed entry that is not
        // there to read (a link to nowhere) is a fault, not an absent watch.
        let found = read_watch(&path)?
            .with_context(|| format!("{} is listed but cannot be read", path.display()))?;
        out.push(found);
    }
    Ok(out)
}

/// Test-only ways to put files in the folder through the store, so tests
/// need no second writer.
#[cfg(test)]
impl Store {
    /// The watch folder.
    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Write `watch` (replacing any file of that id); returns its token.
    pub(super) fn put(&self, watch: &Watch) -> String {
        let mut budget = Budget::new(Duration::from_secs(5));
        let mut txn = self.begin(&mut budget).unwrap();
        txn.delete(&watch.id).unwrap();
        txn.create(watch, None).unwrap()
    }

    /// Write a body under `hash` as given.
    pub(super) fn put_body(&self, hash: &str, bytes: &[u8]) {
        let mut budget = Budget::new(Duration::from_secs(5));
        self.begin(&mut budget)
            .unwrap()
            .write_body(hash, bytes)
            .unwrap();
    }

    /// Delete a watch file.
    pub(super) fn remove(&self, id: &str) {
        let mut budget = Budget::new(Duration::from_secs(5));
        self.begin(&mut budget).unwrap().delete(id).unwrap();
    }
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
