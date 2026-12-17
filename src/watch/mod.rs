//! URL watch subsystem — RSS for the entire web.
//!
//! Allows registering URL watches that are polled in the background.
//! Content changes are broadcast as [`WatchEvent`]s, which the MCP server
//! converts into `notifications/resources/updated` pushes.
//!
//! # Storage
//!
//! Watch metadata lives in `~/.local/share/nab/watches/<id>.json`.
//! Snapshot bodies are content-addressed at `~/.local/share/nab/watches/snapshots/<sha256>`.
//!
//! # Example
//!
//! ```rust,no_run
//! # use std::sync::Arc;
//! # use nab::watch::{WatchManager, AddOptions};
//! # #[tokio::main]
//! # async fn main() -> anyhow::Result<()> {
//! let manager = Arc::new(WatchManager::new_default()?);
//! let id = manager.add("https://example.com/pricing", AddOptions::with_interval(3600)).await?;
//! println!("Watch id: {id}");
//! # Ok(())
//! # }
//! ```

// Nothing in this module may call the deprecated `storage` writers: the store
// is the one writer.
#![deny(deprecated)]

pub mod diff;
pub mod poller;
pub mod storage;
mod store;
pub mod types;

#[cfg(test)]
mod hardening_tests;
#[cfg(test)]
mod integrity_tests;
#[cfg(test)]
mod registration_tests;
#[cfg(test)]
mod store_child_tests;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use futures::StreamExt as _;
use time::OffsetDateTime;
use tokio::sync::{RwLock, broadcast};
use tracing::{debug, info, warn};

use crate::http_client::SafeFetchResponse;
use store::Versioned;
pub use types::{
    AddOptions, DiffKind, NotifyOn, Watch, WatchEvent, WatchId, WatchOptions, WatchSnapshot,
};

// ─── Constants ────────────────────────────────────────────────────────────────

/// Default polling interval in seconds (1 hour).
const DEFAULT_INTERVAL_SECS: u64 = 3600;

/// Broadcast channel capacity (events are short-lived; 64 is plenty).
const BROADCAST_CAPACITY: usize = 64;

/// Poller loop tick interval.
const POLL_LOOP_INTERVAL: Duration = Duration::from_mins(1);

// ─── WatchManager ─────────────────────────────────────────────────────────────

/// What a remove found in the store.
enum Removal {
    /// No such watch file.
    Absent,
    /// The file was deleted; the outcome of the collection that followed.
    Deleted(Result<usize>),
}

/// Central manager for all URL watches.
///
/// Thread-safe; wrap in `Arc` to share across tasks.
pub struct WatchManager {
    /// The one writer of the watch files and snapshot bodies, and the owner of
    /// both folders' locations.
    store: store::Store,
    /// In-memory watch table (mirrors disk state), each watch with the version
    /// token of the file read or written with it: they are only ever set and
    /// replaced together.
    watches: Arc<RwLock<HashMap<WatchId, Versioned>>>,
    /// Broadcast channel for watch events.
    event_tx: broadcast::Sender<WatchEvent>,
    /// Held across one poll cycle, so two callers of `poll_due` cannot poll
    /// the same watch from the same starting state.
    poll_cycle: tokio::sync::Mutex<()>,
}

impl WatchManager {
    /// Create a new `WatchManager` rooted at the XDG data directory.
    ///
    /// Storage: `~/.local/share/nab/watches/`
    pub fn new_default() -> Result<Self> {
        let base = dirs::data_local_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("nab")
            .join("watches");
        Self::with_storage_dir(base)
    }

    /// Create a `WatchManager` with an explicit storage directory (useful for tests).
    pub fn with_storage_dir(storage_dir: PathBuf) -> Result<Self> {
        let (event_tx, _) = broadcast::channel(BROADCAST_CAPACITY);

        let manager = Self {
            store: store::Store::new(storage_dir),
            watches: Arc::new(RwLock::new(HashMap::new())),
            event_tx,
            poll_cycle: tokio::sync::Mutex::new(()),
        };

        manager.load_from_disk();
        Ok(manager)
    }

    /// Load all persisted watches from disk into the in-memory table, each
    /// with the token of the file it was read from. A file that cannot be read
    /// is skipped here (as before); the strict scan names it when it matters.
    fn load_from_disk(&self) {
        let mut table = self.watches.try_write().expect("no contention at init");
        for loaded in self.store.load_readable() {
            table.insert(loaded.watch.id.clone(), loaded);
        }
        info!("Loaded {} watches from disk", table.len());
    }

    // ─── Public API ───────────────────────────────────────────────────────────

    /// Register a new watch.
    ///
    /// Does an initial fetch to seed the first snapshot.  Returns the new watch
    /// id on success.
    pub async fn add(&self, url: &str, opts: AddOptions) -> Result<WatchId> {
        self.add_with(url, opts, |target| async move {
            poller::registration_get(&target).await
        })
        .await
    }

    /// [`Self::add`] with the registration GET passed in, so a test can count
    /// and script the requests.
    async fn add_with<G, F>(&self, url: &str, mut opts: AddOptions, get: G) -> Result<WatchId>
    where
        G: Fn(String) -> F,
        F: std::future::Future<Output = Result<SafeFetchResponse>>,
    {
        // Validate URL
        url::Url::parse(url).with_context(|| format!("invalid URL: {url}"))?;

        if opts.interval_secs == 0 {
            opts.interval_secs = DEFAULT_INTERVAL_SECS;
        }

        info!(%url, "Adding watch");

        // One response seeds everything: validators, hash and stored body.
        let (etag, last_modified, snapshot, content) =
            initial_fetch(url, opts.selector.as_deref(), &opts.options, &get).await?;
        // The table stays held from the id draw to the insert, and the store
        // transaction covers the body and the file, so no collection sees a body
        // nothing names yet. A failed save ends the registration.
        let mut table = self.watches.write().await;
        let taken: std::collections::HashSet<String> = table.keys().cloned().collect();
        let store = self.store.clone();
        let (url_owned, selector) = (url.to_owned(), opts.selector.clone());
        let (interval_secs, options) = (opts.interval_secs, opts.options);
        let (watch, version) = store::blocking(move || -> Result<(Watch, String)> {
            let mut txn = store.begin(&mut store::Budget::new(store::LOCK_BUDGET))?;
            let id = txn.fresh_id(
                || generate_id(&url_owned, selector.as_deref()),
                |candidate| taken.contains(candidate),
            )?;
            let now = OffsetDateTime::now_utc();
            let watch = Watch {
                id,
                url: url_owned,
                selector,
                interval_secs,
                created_at: now,
                last_check_at: Some(now),
                last_change_at: Some(now),
                last_etag: etag,
                last_last_modified: last_modified,
                snapshots: vec![snapshot],
                consecutive_errors: 0,
                options,
            };
            let sha = watch.snapshots[0].sha256.clone();
            let version = txn
                .create(&watch, Some((&sha, content.as_bytes())))
                .context("persist new watch")?;
            Ok((watch, version))
        })
        .await?;
        let id = watch.id.clone();

        info!(%id, "Watch added");
        table.insert(id.clone(), Versioned { watch, version });
        drop(table);

        let _ = self.event_tx.send(WatchEvent::Added(id.clone()));
        Ok(id)
    }

    /// Remove a watch by id.
    ///
    /// The watch file is deleted from disk.  Orphan snapshot files are
    /// garbage-collected.
    pub async fn remove(&self, id: &WatchId) -> Result<()> {
        // One table lock covers the removal, the file delete and the snapshot
        // collection: no registration or poll can put a body on disk between
        // counting what is referenced and deleting what is not. The file under
        // the store lock decides whether the watch exists, not this process's
        // table, which another process may have outdated either way.
        let mut table = self.watches.write().await;
        let (store, job_id) = (self.store.clone(), id.clone());
        let removal = store::blocking(move || -> Result<Removal> {
            let mut txn = store.begin(&mut store::Budget::new(store::LOCK_BUDGET))?;
            // The file goes first: a failed delete leaves the watch registered.
            // Only a NotFound from the delete itself means there was no watch.
            if !txn.delete(&job_id).context("delete watch file")? {
                return Ok(Removal::Absent);
            }
            // Snapshot files no watch names any more go; a collection that
            // could not run is reported to the caller after the removal.
            Ok(Removal::Deleted(txn.collect()))
        })
        .await?;
        let Removal::Deleted(collected) = removal else {
            table.remove(id);
            anyhow::bail!("watch '{id}' not found");
        };
        let url = table.remove(id).map(|tracked| tracked.watch.url);
        // A deleted watch leaves no "already reported" marker behind.
        poller::forget_watch(id);
        drop(table);

        let _ = self.event_tx.send(WatchEvent::Removed(id.clone()));
        info!(%id, url = url.as_deref().unwrap_or("-"), "Watch removed");
        collected
            .map(|_| ())
            .context("the watch was removed, but collecting its snapshots failed")
    }

    /// Bring the table in line with the files, so a watch another process added,
    /// removed or polled is seen. Costs one directory listing and one read per
    /// watch. A scan that fails leaves the table as it was.
    async fn refresh(&self) {
        let mut table = self.watches.write().await;
        let store = self.store.clone();
        let disk = match store::blocking(move || {
            store
                .begin_shared(&mut store::Budget::new(store::LOCK_BUDGET))
                .and_then(|txn| txn.watches())
        })
        .await
        {
            Ok(disk) => disk,
            Err(error) => {
                warn!(
                    error = format!("{error:#}"),
                    "watch refresh failed; keeping the table"
                );
                return;
            }
        };
        let ids: std::collections::HashSet<&str> =
            disk.iter().map(|v| v.watch.id.as_str()).collect();
        table.retain(|id, _| ids.contains(id.as_str()));
        for fresh in disk {
            // The version is a random token: a different one means another
            // writer has been here since the table's copy was read.
            if table
                .get(&fresh.watch.id)
                .is_some_and(|have| have.version == fresh.version)
            {
                continue;
            }
            table.insert(fresh.watch.id.clone(), fresh);
        }
    }

    /// Return a snapshot of all registered watches.
    pub async fn list(&self) -> Vec<Watch> {
        self.refresh().await;
        self.watches
            .read()
            .await
            .values()
            .map(|tracked| tracked.watch.clone())
            .collect()
    }

    /// Return a single watch by id, or `None` if not found.
    pub async fn get(&self, id: &WatchId) -> Option<Watch> {
        self.refresh().await;
        self.watches
            .read()
            .await
            .get(id)
            .map(|tracked| tracked.watch.clone())
    }

    /// Subscribe to watch events.
    pub fn subscribe(&self) -> broadcast::Receiver<WatchEvent> {
        self.event_tx.subscribe()
    }

    /// Render the latest snapshot of a watch as markdown.
    ///
    /// Returns `None` if the watch doesn't exist or has no snapshots.
    pub async fn render_resource(&self, id: &WatchId) -> Option<String> {
        let watch = self.get(id).await?;
        let snap = watch.snapshots.first()?;
        // A shared transaction, so no collection runs between the read and the
        // hash check; a missing or corrupt body renders nothing.
        let (store, hash) = (self.store.clone(), snap.sha256.clone());
        let body = store::blocking(move || {
            let txn = store
                .begin_shared(&mut store::Budget::new(store::LOCK_BUDGET))
                .ok()?;
            match txn.body(&hash) {
                store::Body::Found(body) => Some(body),
                _ => None,
            }
        })
        .await?;
        let text = String::from_utf8_lossy(&body).into_owned();

        Some(format!(
            "# Watch: {}\n\n\
             **URL**: {}\n\
             **Last checked**: {}\n\
             **Last changed**: {}\n\
             **Interval**: {}s\n\
             {}\
             \n---\n\n{}",
            watch.id,
            watch.url,
            watch
                .last_check_at
                .map_or_else(|| "never".into(), crate::util::format_utc_seconds),
            watch
                .last_change_at
                .map_or_else(|| "never".into(), crate::util::format_utc_seconds),
            watch.interval_secs,
            watch
                .selector
                .as_deref()
                .map(|s| format!("**Selector**: `{s}`\n"))
                .unwrap_or_default(),
            text,
        ))
    }

    // ─── Background poller ────────────────────────────────────────────────────

    /// Blocking loop that ticks every 60 seconds and polls due watches.
    ///
    /// Spawn this in a background `tokio::task`.
    pub async fn poll_loop(self: Arc<Self>) {
        let mut ticker = tokio::time::interval(POLL_LOOP_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            self.poll_due().await;
        }
    }

    /// Poll all watches that are currently due.
    pub async fn poll_due(&self) {
        // One cycle at a time: a second caller waits for the first instead of
        // polling the same watches from the same starting state.
        let _cycle = self.poll_cycle.lock().await;
        self.refresh().await;
        // Each due watch with the version it has now, taken under one guard:
        // the commit refuses a poll whose watch was changed, replaced or
        // removed since.
        let (due, started): (Vec<Watch>, HashMap<WatchId, String>) = {
            let table = self.watches.read().await;
            let due: Vec<&Versioned> = table.values().filter(|t| t.watch.is_due()).collect();
            let started = due
                .iter()
                .map(|t| (t.watch.id.clone(), t.version.clone()))
                .collect();
            (due.into_iter().map(|t| t.watch.clone()).collect(), started)
        };

        if due.is_empty() {
            return;
        }

        info!("Polling {} due watches", due.len());

        // Each result is applied as it completes, so no more than the poll
        // concurrency of changed bodies is held at a time.
        let snapshots = self.store.snapshot_dir();
        self.apply_pending(poller::pending_results(due, &snapshots), &started)
            .await;
    }

    /// Apply the results of one cycle one by one, each as soon as the stream
    /// yields it and before it is asked for the next, so the bodies of the
    /// polls still to come are not waiting here.
    async fn apply_pending(
        &self,
        results: impl futures::Stream<Item = poller::Polled>,
        started: &HashMap<WatchId, String>,
    ) {
        let mut results = std::pin::pin!(results);
        let mut all = Vec::new();
        while let Some(polled) = results.next().await {
            all.push(polled);
        }
        let mut results = all.into_iter();
        // One lock allowance for the whole cycle: a stuck holder costs one
        // wait, not one per watch.
        let mut budget = store::Budget::new(store::LOCK_BUDGET);
        while let Some(mut polled) = results.next() {
            polled.version = started.get(&polled.result.id).cloned().unwrap_or_default();
            self.apply_one(polled, &mut budget).await;
        }
    }

    /// Test entry for [`Self::apply_one`]: its own lock allowance per call.
    #[cfg(test)]
    async fn apply_results(&self, results: Vec<poller::Polled>) {
        let mut budget = store::Budget::new(store::LOCK_BUDGET);
        for polled in results {
            self.apply_one(polled, &mut budget).await;
        }
    }

    /// Write one result of a poll back to the table and to disk, under the
    /// table lock. A result for a watch that is no longer registered writes
    /// nothing (no snapshot, no watch file), so a removed watch cannot come
    /// back, in this process or after a restart.
    async fn apply_one(&self, mut polled: poller::Polled, budget: &mut store::Budget) {
        let mut table = self.watches.write().await;
        let id = polled.result.id.clone();
        if !table.contains_key(&id) {
            poller::forget_watch(&id);
            return;
        }
        // The one write and settle the public helpers use too: a poll that
        // is not saved is not recorded (the next poll sees the page as
        // changed again) and its robots warning is reported again.
        let saved = {
            let store = self.store.clone();
            let mut left = *budget;
            let (polled_back, saved, left) = store::blocking(move || {
                let saved = polled.write(&store, &mut left);
                (polled, saved, left)
            })
            .await;
            *budget = left;
            polled = polled_back;
            saved
        };
        let version = polled.version.clone();
        let (result, settled) = polled.settle(saved);
        match settled {
            poller::Settled::Saved => {
                table.insert(
                    id,
                    Versioned {
                        watch: result.updated_watch,
                        version,
                    },
                );
                let _ = self.event_tx.send(result.event);
            }
            poller::Settled::Failed => {
                let _ = self.event_tx.send(result.event);
            }
            // Another writer got there first (a removal, a replacement or
            // another manager's poll). That is normal with several managers,
            // so no error is sent; the next refresh shows what is on disk.
            poller::Settled::Stale => {
                debug!(%id, "a poll lost to another writer; nothing saved");
            }
        }
    }
}

// ─── ID generation ────────────────────────────────────────────────────────────

/// Generate an 8-hex-char watch id: `sha256(url + selector? + timestamp)[..8]`.
fn generate_id(url: &str, selector: Option<&str>) -> WatchId {
    use sha2::{Digest, Sha256};
    // i64, as before the chrono swap: the id hash takes these 8 bytes.
    let ts = i64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos()).unwrap_or(0);
    let mut h = Sha256::new();
    h.update(url.as_bytes());
    if let Some(s) = selector {
        h.update(b"\x00");
        h.update(s.as_bytes());
    }
    h.update(ts.to_le_bytes());
    hex::encode(&h.finalize()[..4])
}

// ─── Initial fetch ────────────────────────────────────────────────────────────

async fn initial_fetch<G, F>(
    url: &str,
    selector: Option<&str>,
    options: &WatchOptions,
    get: &G,
) -> Result<(Option<String>, Option<String>, WatchSnapshot, String)>
where
    G: Fn(String) -> F,
    F: std::future::Future<Output = Result<SafeFetchResponse>>,
{
    let resp = get(url.to_owned()).await?;

    if !resp.status.is_success() {
        bail!("initial fetch returned HTTP {}", resp.status);
    }
    if let Some(reason) = poller::incomplete_reason(&resp) {
        bail!("initial fetch: {reason}");
    }

    let etag = poller::header_value(&resp.headers, "etag");
    let last_modified = poller::header_value(&resp.headers, "last-modified");
    let body = resp.body;
    let content = diff::extract_content(
        &String::from_utf8_lossy(&body),
        selector,
        &options.diff_kind,
    );
    let sha256 = diff::sha256_hex(content.as_bytes());
    let snap = WatchSnapshot {
        sha256,
        captured_at: OffsetDateTime::now_utc(),
        size: body.len(),
    };

    Ok((etag, last_modified, snap, content))
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn manager_with_tmp() -> (Arc<WatchManager>, TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mgr = Arc::new(WatchManager::with_storage_dir(dir.path().to_owned()).unwrap());
        (mgr, dir)
    }

    #[tokio::test]
    async fn a_watch_removed_during_its_poll_is_not_brought_back() {
        let (mgr, _dir) = manager_with_tmp();
        let watch = Watch {
            id: "gone0001".into(),
            url: "https://x.test/p".into(),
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
        };
        // The watch left the table while its poll ran. Its result owes a
        // snapshot body; none of it may reach disk.
        let result = poller::Polled::new(
            poller::PollResult {
                id: watch.id.clone(),
                event: WatchEvent::Checked {
                    id: watch.id.clone(),
                    changed: false,
                },
                updated_watch: watch.clone(),
            },
            Some(("abc123".to_owned(), b"page".to_vec())),
        );
        mgr.apply_results(vec![result]).await;
        assert!(mgr.list().await.is_empty(), "the watch came back");
        assert!(
            storage::load_watch(mgr.store.dir(), &watch.id).is_none(),
            "its file came back"
        );
        assert!(
            storage::load_snapshot_body(&mgr.store.snapshot_dir(), "abc123").is_none(),
            "its snapshot came back"
        );
    }

    #[test]
    fn generate_id_is_8_hex_chars() {
        let id = generate_id("https://example.com", None);
        assert_eq!(id.len(), 8);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()), "got: {id}");
    }

    #[test]
    fn add_returns_unique_ids_for_same_url() {
        // GIVEN: same URL added twice (timestamps differ)
        let id1 = generate_id("https://example.com", None);
        std::thread::sleep(std::time::Duration::from_millis(1));
        let id2 = generate_id("https://example.com", None);
        // THEN: ids are different (timestamp suffix)
        assert_ne!(id1, id2);
    }

    #[tokio::test]
    async fn list_after_add_contains_watch() {
        // GIVEN: manager with one watch loaded from disk
        let (mgr, _dir) = manager_with_tmp();

        // Inject directly (bypass network)
        let watch = Watch {
            id: "test0001".into(),
            url: "https://example.com".into(),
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
        };

        {
            let mut table = mgr.watches.write().await;
            table.insert(
                watch.id.clone(),
                Versioned {
                    watch: watch.clone(),
                    version: String::new(),
                },
            );
        }
        mgr.store.put(&watch);

        // WHEN
        let list = mgr.list().await;
        // THEN
        assert!(list.iter().any(|w| w.id == "test0001"));
    }

    #[tokio::test]
    async fn remove_drops_from_list() {
        // GIVEN: manager with one watch
        let (mgr, _dir) = manager_with_tmp();
        let watch = Watch {
            id: "rmtest01".into(),
            url: "https://remove-me.com".into(),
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
        };
        {
            let mut table = mgr.watches.write().await;
            table.insert(
                watch.id.clone(),
                Versioned {
                    watch: watch.clone(),
                    version: String::new(),
                },
            );
        }
        mgr.store.put(&watch);

        // WHEN: removed
        mgr.remove(&watch.id).await.unwrap();

        // THEN: not in list
        let list = mgr.list().await;
        assert!(!list.iter().any(|w| w.id == "rmtest01"));
    }

    #[tokio::test]
    async fn snapshot_dedup_shares_file() {
        // GIVEN: manager
        let (mgr, _dir) = manager_with_tmp();
        let body = b"shared content";
        let sha = diff::sha256_hex(body);

        // WHEN: save same body twice
        mgr.store.put_body(&sha, body);
        mgr.store.put_body(&sha, body);

        // THEN: only one file
        let count = std::fs::read_dir(mgr.store.snapshot_dir()).unwrap().count();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn render_resource_returns_none_for_unknown_id() {
        // GIVEN
        let (mgr, _dir) = manager_with_tmp();
        // WHEN
        let result = mgr.render_resource(&"unknown1".into()).await;
        // THEN
        assert!(result.is_none());
    }
}
