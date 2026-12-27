// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Background HTTP polling for due watches.
//!
//! `poll_one` fetches a single watch URL with conditional-GET headers,
//! compares the body hash to the previous snapshot, and updates state accordingly.

use std::time::Duration;

use anyhow::Context as _;
use futures::StreamExt as _;
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, HeaderValue, IF_MODIFIED_SINCE, IF_NONE_MATCH, USER_AGENT};
use time::OffsetDateTime;
use tracing::{info, warn};

use super::diff::{diff_summary, extract_content, sha256_hex};
use super::storage::prune_snapshots;
use super::types::{Watch, WatchEvent, WatchId, WatchSnapshot};
use crate::error::NabError;
use crate::http_client::{
    AcceleratedClient, Redirects, Route, SafeFetchConfig, SafeFetchResponse, SafeRequestOptions,
};
use crate::robots::{Checked, Reason, RobotsCache, fetch_checked, no_pace};
use crate::ssrf::SsrfPolicy;

/// Most redirects a poll follows.
const MAX_REDIRECTS: u32 = 5;

/// Most redirects the registration fetch follows.
const REGISTRATION_REDIRECTS: u32 = 10;

/// Maximum concurrency for parallel polls. The Hacker News front page uses it
/// too, for its story requests, which open a connection each.
pub(crate) const MAX_CONCURRENT_POLLS: usize = 8;

/// Minimum polling interval (guards against accidental rapid-fire polls).
const MIN_INTERVAL_SECS: u64 = 30;

/// Maximum backoff interval (24 hours).
const MAX_BACKOFF_SECS: u64 = 86_400;

/// Mute after this many consecutive errors.
const MUTE_AFTER_ERRORS: u32 = 5;

/// User-Agent used for watch polling requests.
pub const WATCH_USER_AGENT: &str =
    "nab-watch/0.7 (https://github.com/MikkoParkkola/nab; web monitoring bot)";

/// Result of polling a single watch.
pub struct PollResult {
    pub id: WatchId,
    pub event: WatchEvent,
    pub updated_watch: Watch,
}

/// Poll all watches in `due` in parallel (capped at [`MAX_CONCURRENT_POLLS`]).
///
/// Returns one `PollResult` per watch, in the order of `due`. Each poll is
/// saved to disk; when a save fails, that result carries an `Error` event and
/// the watch as it was given (no new snapshot, no new validators), so
/// `updated_watch` advances the watch's state only for a poll that was saved.
/// The manager uses [`pending_results`] instead and saves a result itself,
/// only for a watch still registered.
pub async fn poll_batch(
    due: Vec<Watch>,
    storage_dir: &std::path::Path,
    snapshot_dir: &std::path::Path,
) -> Vec<PollResult> {
    // In the order of `due`, whatever order the polls end in: a caller that
    // pairs a result with its watch by position gets the right one. One lock
    // allowance covers the whole batch's writes, and each write runs on a
    // blocking worker.
    let budget = std::sync::Arc::new(std::sync::Mutex::new(super::store::Budget::new(
        super::store::LOCK_BUDGET,
    )));
    bounded_in_order(due, MAX_CONCURRENT_POLLS, |watch| {
        poll_noting_version(watch, storage_dir, snapshot_dir)
    })
    .then(|pending| {
        let budget = std::sync::Arc::clone(&budget);
        let storage_dir = storage_dir.to_path_buf();
        async move {
            match pending {
                Ok(polled) => persist_blocking(polled, storage_dir, budget).await,
                // Refused before the fetch: nothing to persist.
                Err(refused) => *refused,
            }
        }
    })
    .collect()
    .await
}

/// [`Polled::persist`] on a blocking worker, spending the shared allowance.
async fn persist_blocking(
    polled: Polled,
    storage_dir: std::path::PathBuf,
    budget: std::sync::Arc<std::sync::Mutex<super::store::Budget>>,
) -> PollResult {
    super::store::blocking(move || {
        let lock = || {
            budget
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        let mut left = *lock();
        let result = polled.persist(&storage_dir, &mut left);
        *lock() = left;
        result
    })
    .await
}

/// What a poll's write did.
pub(super) enum Written {
    Saved,
    /// The stored watch is no longer the one the poll started from.
    Stale,
}

/// What a settled poll came to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Settled {
    Saved,
    /// Lost to another writer: normal with several managers.
    Stale,
    /// The write failed.
    Failed,
}

/// What a committed poll does to the "already reported" robots marker.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Marker {
    /// A disallowed skip: the warning has been reported.
    Set,
    /// Any other outcome: the next disallowed skip is reported anew.
    Clear,
}

/// A poll's outcome with the writes it owes: nothing is on disk yet, and the
/// robots marker is untouched until the poll commits.
pub(super) struct Polled {
    pub(super) result: PollResult,
    /// The new snapshot's hash and body, when the page changed.
    pub(super) body: Option<(String, Vec<u8>)>,
    /// The watch as the poll was given it: what a failed save leaves in force.
    previous: Watch,
    /// The version token of the watch's file when the poll started; after a
    /// successful write, the one the write left. The manager keeps it beside
    /// the watch.
    pub(super) version: String,
    marker: Marker,
}

impl Polled {
    fn outcome(
        previous: Watch,
        result: PollResult,
        body: Option<(String, Vec<u8>)>,
        marker: Marker,
    ) -> Self {
        Self {
            result,
            body,
            previous,
            version: String::new(),
            marker,
        }
    }

    fn without_body(previous: Watch, result: PollResult) -> Self {
        Self::outcome(previous, result, None, Marker::Clear)
    }

    /// A poll built from a result alone, for tests of the manager.
    #[cfg(test)]
    pub(super) fn new(result: PollResult, body: Option<(String, Vec<u8>)>) -> Self {
        let previous = result.updated_watch.clone();
        Self::outcome(previous, result, body, Marker::Clear)
    }

    /// Writes the snapshot body, then the watch, in one store transaction, and
    /// only when the stored watch still has the version the poll started from.
    /// The one write routine of the manager and the public helpers. `budget`
    /// is the lock-wait allowance of the whole batch, spent across its writes.
    pub(super) fn write(
        &mut self,
        store: &super::store::Store,
        budget: &mut super::store::Budget,
    ) -> anyhow::Result<Written> {
        let mut txn = store.begin(budget)?;
        let body = self.body.take();
        let body = body
            .as_ref()
            .map(|(hash, bytes)| (hash.as_str(), bytes.as_slice()));
        match txn.commit(&self.version, &self.result.updated_watch, body)? {
            super::store::Commit::Saved(version) => {
                self.version = version;
                // A poll that dropped snapshots from the watch (a prune)
                // collects the bodies no watch names now, in this same
                // transaction. A failed collection leaves them for the next
                // prune or removal; it never fails the poll.
                let kept: std::collections::HashSet<&str> = self
                    .result
                    .updated_watch
                    .snapshots
                    .iter()
                    .map(|s| s.sha256.as_str())
                    .collect();
                let pruned = self
                    .previous
                    .snapshots
                    .iter()
                    .any(|s| !kept.contains(s.sha256.as_str()));
                if pruned {
                    let collected = txn.collect();
                    if let Err(e) = collected {
                        warn!(id = %self.previous.id, error = %e, "collecting pruned snapshots failed");
                    }
                }
                Ok(Written::Saved)
            }
            super::store::Commit::Dropped => Ok(Written::Stale),
        }
    }

    /// The poll after its write. A saved poll moves the robots marker and keeps
    /// its result. A failed or stale one reports it, hands back the watch it
    /// was given (never the unsaved snapshot or validators) and leaves the
    /// marker alone, so a warning it raised is reported again. A stale poll
    /// lost to another writer (a removal, a replacement or another poll):
    /// that is normal with several managers, so the caller decides whether to
    /// tell anyone.
    pub(super) fn settle(mut self, saved: anyhow::Result<Written>) -> (PollResult, Settled) {
        match saved {
            Ok(Written::Saved) => {
                match self.marker {
                    Marker::Set => {
                        // Two overlapping polls of one watch can both have
                        // seen the marker unset; only the one that sets it
                        // reports the warning, the other is a quiet check.
                        let newly_set = DISALLOWED
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(self.result.id.clone());
                        if !newly_set {
                            self.result.event = WatchEvent::Checked {
                                id: self.result.id.clone(),
                                changed: false,
                            };
                        }
                    }
                    Marker::Clear => forget_watch(&self.result.id),
                }
                (self.result, Settled::Saved)
            }
            Ok(Written::Stale) => {
                self.result.event = WatchEvent::Error {
                    id: self.result.id.clone(),
                    error: "the watch was changed, replaced or removed by someone else while it \
                            was polled; nothing was saved"
                        .to_owned(),
                };
                self.result.updated_watch = self.previous;
                (self.result, Settled::Stale)
            }
            Err(error) => {
                self.result.event = WatchEvent::Error {
                    id: self.result.id.clone(),
                    error: format!("could not save the poll: {error:#}"),
                };
                self.result.updated_watch = self.previous;
                (self.result, Settled::Failed)
            }
        }
    }

    /// Writes and settles in one step, as the public helpers do. The snapshot
    /// folder is the store's own (`<storage_dir>/snapshots`); the helpers refuse
    /// any other before they poll.
    fn persist(
        mut self,
        storage_dir: &std::path::Path,
        budget: &mut super::store::Budget,
    ) -> PollResult {
        let store = super::store::Store::new(storage_dir.to_path_buf());
        let saved = self.write(&store, budget);
        self.settle(saved).0
    }
}

/// The poll results as they complete, at most [`MAX_CONCURRENT_POLLS`] polls
/// in flight, so a caller that applies each result before asking for the next
/// holds no more than that many changed bodies at once. Nothing is written.
pub(super) fn pending_results(
    due: Vec<Watch>,
    snapshot_dir: &std::path::Path,
) -> impl futures::Stream<Item = Polled> + '_ {
    pending_results_with(due, move |watch| poll_pending(watch, snapshot_dir))
}

/// [`pending_results`] with the poll of one watch passed in, so a test can
/// count how many polls run at once without a network.
fn pending_results_with<F, Fut>(
    due: Vec<Watch>,
    poll: F,
) -> impl futures::Stream<Item = Fut::Output>
where
    F: FnMut(Watch) -> Fut,
    Fut: std::future::Future,
{
    bounded(due, MAX_CONCURRENT_POLLS, poll)
}

/// `work` on every item, at most `limit` at a time, each output yielded as it
/// completes.
fn bounded<T, F, Fut>(
    items: Vec<T>,
    limit: usize,
    work: F,
) -> impl futures::Stream<Item = Fut::Output>
where
    F: FnMut(T) -> Fut,
    Fut: std::future::Future,
{
    futures::stream::iter(items)
        .map(work)
        .buffer_unordered(limit)
}

/// [`bounded`], with the outputs in the order of `items`.
pub(crate) fn bounded_in_order<T, F, Fut>(
    items: Vec<T>,
    limit: usize,
    work: F,
) -> impl futures::Stream<Item = Fut::Output>
where
    F: FnMut(T) -> Fut,
    Fut: std::future::Future,
{
    futures::stream::iter(items).map(work).buffered(limit)
}

/// Poll a single watch URL.
///
/// Handles:
/// - Conditional `GET` (`ETag` / `If-Modified-Since`)
/// - 304 Not Modified → check counted, no change event
/// - 429 / 503 → adaptive backoff (doubles interval, cap at 24h)
/// - 200 with identical hash → no event
/// - 200 with different hash → `Changed` event, snapshot saved
/// - Connection / other errors → error event, consecutive error count incremented
/// - 5 consecutive errors → watch muted (`interval_secs = 0`)
pub async fn poll_one(
    watch: Watch,
    storage_dir: &std::path::Path,
    snapshot_dir: &std::path::Path,
) -> PollResult {
    match poll_noting_version(watch, storage_dir, snapshot_dir).await {
        Ok(polled) => {
            let budget = std::sync::Arc::new(std::sync::Mutex::new(super::store::Budget::new(
                super::store::LOCK_BUDGET,
            )));
            persist_blocking(polled, storage_dir.to_path_buf(), budget).await
        }
        Err(refused) => *refused,
    }
}

/// A poll the helpers refuse before the fetch: the watch as given and an error
/// event, nothing polled and nothing written.
fn refused(watch: Watch, reason: &str) -> Box<PollResult> {
    Box::new(PollResult {
        id: watch.id.clone(),
        event: WatchEvent::Error {
            id: watch.id.clone(),
            error: reason.to_owned(),
        },
        updated_watch: watch,
    })
}

/// [`poll_pending`] for a caller that has no table: notes the version of the
/// watch's file before the fetch, so the commit can tell a stale poll. A
/// snapshot folder other than the store's, or a copy of the watch that is not
/// what the file holds, is refused here (boxed: the refusal is the rare path).
async fn poll_noting_version(
    watch: Watch,
    storage_dir: &std::path::Path,
    snapshot_dir: &std::path::Path,
) -> Result<Polled, Box<PollResult>> {
    let store = super::store::Store::new(storage_dir.to_path_buf());
    if store.snapshot_dir() != snapshot_dir {
        return Err(refused(
            watch,
            "the snapshot folder must be <storage_dir>/snapshots: one snapshot folder per \
             watch folder; nothing was polled",
        ));
    }
    let (read, asked) = (store, watch.clone());
    let version = match super::store::blocking(move || read.version_for(&asked)).await {
        Ok(version) => version,
        Err(error) => return Err(refused(watch, &format!("{error:#}; nothing was polled"))),
    };
    let mut polled = poll_pending(watch, snapshot_dir).await;
    polled.version = version;
    Ok(polled)
}

/// The watch as the request sees it. A missing or damaged latest body needs
/// the full page once, so then the request carries no validators and cannot be
/// answered with a 304; the snapshot history is untouched.
fn request_view(watch: &Watch, snapshot_dir: &std::path::Path) -> Watch {
    let body_gap = watch.snapshots.first().is_some_and(|latest| {
        !matches!(
            super::store::body_state(snapshot_dir, &latest.sha256),
            super::store::Body::Found(_)
        )
    });
    if body_gap {
        Watch {
            last_etag: None,
            last_last_modified: None,
            ..watch.clone()
        }
    } else {
        watch.clone()
    }
}

/// [`poll_one`] without the writes. Only `snapshot_dir` is read, for the
/// previous snapshot's body.
pub(super) async fn poll_pending(watch: Watch, snapshot_dir: &std::path::Path) -> Polled {
    // Body reads and hashing run on blocking workers, never on an async one.
    let (asked, dir) = (watch.clone(), snapshot_dir.to_path_buf());
    let request_view = super::store::blocking(move || request_view(&asked, &dir)).await;
    let result = match watch_client() {
        Ok(client) => fetch_with_conditional_get(&client, &request_view).await,
        Err(e) => Err(e),
    };

    match result {
        Err(e) => handle_fetch_error(watch, format!("{e:#}")),
        Ok(FetchOutcome::Skipped { url, reason }) => handle_robots_skip(watch, &url, reason),
        Ok(FetchOutcome::NotModified) => handle_not_modified(watch),
        Ok(FetchOutcome::Incomplete(reason)) => handle_fetch_error(watch, reason),
        Ok(FetchOutcome::Backoff { status }) => handle_backoff(watch, status),
        Ok(FetchOutcome::Body {
            body,
            etag,
            last_modified,
        }) => {
            let dir = snapshot_dir.to_path_buf();
            super::store::blocking(move || handle_body(watch, &body, etag, last_modified, &dir))
                .await
        }
    }
}

/// Forget the disallowed marker of a watch: it ended up somewhere else (any
/// outcome but a disallowed skip) or no longer exists.
pub(super) fn forget_watch(id: &WatchId) {
    DISALLOWED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(id);
}

/// A poll robots.txt kept from requesting `url`. Not an error: no error
/// count, no back-off. The first disallowed poll is reported as an event;
/// the polls after it, while still disallowed, are quiet checks. An
/// unreachable robots.txt is reported every time, as it may clear. Nothing is
/// marked here: the marker follows the poll's commit (see [`Polled::settle`]),
/// so a poll that is not saved reports its warning again.
fn handle_robots_skip(mut watch: Watch, url: &str, reason: Reason) -> Polled {
    let previous = watch.clone();
    watch.last_check_at = Some(OffsetDateTime::now_utc());
    let (first, marker) = match reason {
        Reason::Disallowed => (
            !DISALLOWED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&watch.id),
            Marker::Set,
        ),
        // Reported every time, and it ends a run of disallowed polls.
        Reason::Unreachable => (true, Marker::Clear),
    };
    let event = if first {
        warn!(id = %watch.id, url = %url, "robots.txt: {}", reason.describe());
        WatchEvent::Error {
            id: watch.id.clone(),
            error: format!("{url}: {} (nab-watch)", reason.describe()),
        }
    } else {
        WatchEvent::Checked {
            id: watch.id.clone(),
            changed: false,
        }
    };
    Polled::outcome(
        previous,
        PollResult {
            id: watch.id.clone(),
            event,
            updated_watch: watch,
        },
        None,
        marker,
    )
}

// ─── Fetch ────────────────────────────────────────────────────────────────────

#[derive(Debug)]
enum FetchOutcome {
    NotModified,
    Backoff {
        status: u16,
    },
    /// robots.txt keeps this poll from requesting `url` (the watch's URL or a
    /// redirect target).
    Skipped {
        url: String,
        reason: Reason,
    },
    /// The response is not the whole page (cut at the size cap, or a 206).
    Incomplete(String),
    Body {
        body: bytes::Bytes,
        etag: Option<String>,
        last_modified: Option<String>,
    },
}

/// The robots.txt token the watcher goes by.
const ROBOTS_AGENT: &str = "nab-watch";

/// How long a watched site's robots.txt is kept: the poll interval is
/// usually far shorter, and the site's own caching hint is at most a day
/// (RFC 9309 2.4). An unreachable one is asked again at the next poll.
const ROBOTS_TTL: Duration = Duration::from_hours(24);

static ROBOTS: std::sync::LazyLock<RobotsCache> =
    std::sync::LazyLock::new(|| RobotsCache::new(ROBOTS_TTL, Duration::ZERO));

/// Watches whose last poll was skipped as disallowed: only the first of a run
/// of such polls is reported as an event. In memory; a restart reports once
/// more.
static DISALLOWED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<WatchId>>> =
    std::sync::LazyLock::new(Default::default);

/// The options of a request for a watch: its own User-Agent and the SSRF
/// policy of the environment (MIK-11358). Redirects are `request_safe`'s,
/// vetted hop by hop.
fn watch_options(max_redirects: u32) -> SafeRequestOptions {
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static(WATCH_USER_AGENT));
    SafeRequestOptions {
        headers,
        config: SafeFetchConfig {
            max_redirects,
            prefer_markdown: false,
            ..SafeFetchConfig::default()
        },
        ssrf_policy: SsrfPolicy::from_env(),
        ..SafeRequestOptions::default()
    }
}

/// Why a response is not the whole page, if it is not: cut at the body size
/// cap, or a 206 Partial Content. Such a body is never a snapshot, and its
/// validators would not match the whole page.
pub(super) fn incomplete_reason(response: &SafeFetchResponse) -> Option<String> {
    if response.truncated {
        return Some(format!(
            "response larger than the {} MiB size cap: not taken as a snapshot",
            crate::ssrf::DEFAULT_MAX_BODY_SIZE / (1024 * 1024)
        ));
    }
    response
        .cap_note()
        .map(|note| format!("the response is not the whole page ({note}): not taken as a snapshot"))
}

/// Runs `work` under one deadline: a watch request with all its hops,
/// robots.txt requests included, ends at `limit`.
async fn within<T>(
    limit: Duration,
    work: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::time::timeout(limit, work)
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out after {limit:?}")))
}

/// The time one watch request may take in all, redirects and robots.txt
/// requests included. Each robots.txt lookup is already bounded at 10 s on
/// its own, so this only catches a runaway chain: it is set well above what
/// a few slow answers add up to, and a redirect chain of slow but answering
/// servers is no failed poll.
const REQUEST_DEADLINE: Duration = Duration::from_secs(120);

/// A response header's value, by name. A value that was not text (the
/// `<binary>` placeholder of the response type) is no value: it is never
/// stored as a validator.
pub(super) fn header_value(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.clone())
        .filter(|value| value != "<binary>")
}

/// Paces every request of a poll (robots.txt lookups and redirect hops
/// included) per domain, against the whole process: the MCP `fetch_batch`
/// tool shares this pacer. No pacing logic lives here (the pacer reads the
/// host in lower case without a trailing dot), so the copy in the MCP tool
/// cannot drift from it.
fn paced(hop: &url::Url) -> futures::future::BoxFuture<'static, ()> {
    let domain = hop.host_str().unwrap_or_default().to_owned();
    Box::pin(async move { crate::rate_limit::shared_domain_pacer().wait(&domain).await })
}

/// The statuses that decide a poll by themselves: every one but a success
/// (not modified, the two that back the watch off, and the errors). Their body
/// is not read, so a stalled or large one cannot turn them into a failed poll.
fn status_alone_decides(status: StatusCode) -> bool {
    !status.is_success()
}

async fn fetch_with_conditional_get(
    client: &AcceleratedClient,
    watch: &Watch,
) -> anyhow::Result<FetchOutcome> {
    let mut options = watch_options(MAX_REDIRECTS);
    for (name, validator) in [
        (IF_NONE_MATCH, &watch.last_etag),
        (IF_MODIFIED_SINCE, &watch.last_last_modified),
    ] {
        // A validator an older build stored from a non-text header is no
        // validator.
        if let Some(value) = validator.as_deref().filter(|value| *value != "<binary>") {
            options.headers.insert(name, HeaderValue::from_str(value)?);
        }
    }
    let checked = within(
        REQUEST_DEADLINE,
        fetch_checked(
            client,
            &ROBOTS,
            ROBOTS_AGENT,
            &watch.url,
            options,
            &paced,
            Some(status_alone_decides),
        ),
    )
    .await
    .context("HTTP request failed")?;
    let response = match checked {
        Checked::Fetched(response) => response,
        Checked::Skipped { url, reason } => return Ok(FetchOutcome::Skipped { url, reason }),
    };

    match response.status {
        StatusCode::NOT_MODIFIED => Ok(FetchOutcome::NotModified),
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
            Ok(FetchOutcome::Backoff {
                status: response.status.as_u16(),
            })
        }
        status if !status.is_success() => anyhow::bail!("HTTP {status}"),
        // A body that is not the whole page is never a snapshot, never a
        // source of validators.
        _ if incomplete_reason(&response).is_some() => Ok(FetchOutcome::Incomplete(
            incomplete_reason(&response).unwrap_or_default(),
        )),
        _ => Ok(FetchOutcome::Body {
            etag: header_value(&response.headers, "etag"),
            last_modified: header_value(&response.headers, "last-modified"),
            body: response.body,
        }),
    }
}

// ─── Outcome handlers ─────────────────────────────────────────────────────────

fn handle_fetch_error(mut watch: Watch, error: String) -> Polled {
    let previous = watch.clone();
    watch.consecutive_errors += 1;
    watch.last_check_at = Some(OffsetDateTime::now_utc());

    if watch.consecutive_errors >= MUTE_AFTER_ERRORS {
        warn!(
            id = %watch.id,
            url = %watch.url,
            errors = watch.consecutive_errors,
            "Watch muted after {} consecutive errors",
            MUTE_AFTER_ERRORS,
        );
        watch.interval_secs = 0; // muted
    }

    let event = WatchEvent::Error {
        id: watch.id.clone(),
        error,
    };
    Polled::without_body(
        previous,
        PollResult {
            id: watch.id.clone(),
            event,
            updated_watch: watch,
        },
    )
}

fn handle_not_modified(mut watch: Watch) -> Polled {
    let previous = watch.clone();
    info!(id = %watch.id, url = %watch.url, "304 Not Modified");
    watch.consecutive_errors = 0;
    watch.last_check_at = Some(OffsetDateTime::now_utc());

    let event = WatchEvent::Checked {
        id: watch.id.clone(),
        changed: false,
    };
    Polled::without_body(
        previous,
        PollResult {
            id: watch.id.clone(),
            event,
            updated_watch: watch,
        },
    )
}

fn handle_backoff(mut watch: Watch, status: u16) -> Polled {
    let previous = watch.clone();
    let old_interval = watch.interval_secs;
    let new_interval = (old_interval * 2).clamp(MIN_INTERVAL_SECS, MAX_BACKOFF_SECS);
    watch.interval_secs = new_interval;
    watch.last_check_at = Some(OffsetDateTime::now_utc());

    warn!(
        id = %watch.id,
        url = %watch.url,
        http_status = status,
        old_interval_secs = old_interval,
        new_interval_secs = new_interval,
        "Adaptive backoff applied",
    );

    let event = WatchEvent::Error {
        id: watch.id.clone(),
        error: format!("HTTP {status} — interval backed off to {new_interval}s"),
    };
    Polled::without_body(
        previous,
        PollResult {
            id: watch.id.clone(),
            event,
            updated_watch: watch,
        },
    )
}

fn handle_body(
    mut watch: Watch,
    body: &bytes::Bytes,
    etag: Option<String>,
    last_modified: Option<String>,
    snapshot_dir: &std::path::Path,
) -> Polled {
    let previous = watch.clone();
    let now = OffsetDateTime::now_utc();
    watch.consecutive_errors = 0;
    watch.last_check_at = Some(now);
    watch.last_etag = etag;
    watch.last_last_modified = last_modified;

    let content = extract_content(
        &String::from_utf8_lossy(body),
        watch.selector.as_deref(),
        &watch.options.diff_kind,
    );
    let new_hash = sha256_hex(content.as_bytes());

    let last_hash = watch.snapshots.first().map(|s| s.sha256.as_str());
    let changed = last_hash != Some(new_hash.as_str());

    if changed {
        // The baseline is read through the verified reader: a missing or
        // damaged one is reported as such, never diffed.
        let summary = match watch.snapshots.first() {
            None => diff_summary("", &content),
            Some(latest) => match super::store::body_state(snapshot_dir, &latest.sha256) {
                super::store::Body::Found(bytes) => {
                    diff_summary(&String::from_utf8_lossy(&bytes), &content)
                }
                fault => format!(
                    "content changed; the baseline snapshot is unavailable ({fault:?}), so no diff"
                ),
            },
        };

        let snap = WatchSnapshot {
            sha256: new_hash.clone(),
            captured_at: now,
            size: body.len(),
        };

        // Prepend so index 0 is always the latest.
        watch.snapshots.insert(0, snap);

        // Prune old snapshots.
        prune_snapshots(&mut watch.snapshots, watch.options.max_snapshots);

        watch.last_change_at = Some(now);
        info!(id = %watch.id, url = %watch.url, %summary, "Content changed");

        let event = WatchEvent::Changed {
            id: watch.id.clone(),
            summary,
        };
        Polled::outcome(
            previous,
            PollResult {
                id: watch.id.clone(),
                event,
                updated_watch: watch,
            },
            Some((new_hash, content.into_bytes())),
            Marker::Clear,
        )
    } else {
        let event = WatchEvent::Checked {
            id: watch.id.clone(),
            changed: false,
        };
        // The page is the one stored, but the stored body is missing or fails
        // its hash: this fetch holds the right bytes, so it repairs the body.
        // Only the latest snapshot is repaired; an older one stays a gap.
        let repair = match super::store::body_state(snapshot_dir, &new_hash) {
            super::store::Body::Found(_) => None,
            fault => {
                warn!(
                    id = %watch.id,
                    url = %watch.url,
                    fault = ?fault,
                    "stored snapshot body is missing or damaged; repairing it from this fetch",
                );
                Some((new_hash, content.into_bytes()))
            }
        };
        Polled::outcome(
            previous,
            PollResult {
                id: watch.id.clone(),
                event,
                updated_watch: watch,
            },
            repair,
            Marker::Clear,
        )
    }
}

// ─── HTTP client ──────────────────────────────────────────────────────────────

/// The client of a watch request, guarded under the environment's SSRF
/// policy (MIK-11358). It does not follow redirects: `request_safe` does,
/// vetting each hop, with the target's robots.txt asked first.
fn watch_client() -> anyhow::Result<AcceleratedClient> {
    // The watcher's own User-Agent is the client's, so it survives a hop to
    // another origin, which drops the request's own headers.
    AcceleratedClient::new_guarded_as(
        SsrfPolicy::from_env(),
        Redirects::NoFollow,
        &Route::Environment,
        WATCH_USER_AGENT,
    )
}

/// The GET that seeds a new watch, under the same checks as a poll. A URL (or
/// redirect target) robots.txt keeps the watcher from is refused, with the
/// reason.
pub(super) async fn registration_get(url: &str) -> anyhow::Result<SafeFetchResponse> {
    let client = watch_client()?;
    let options = watch_options(REGISTRATION_REDIRECTS);
    // An SSRF refusal stays the message of the error; any other failure is
    // named as the initial fetch's.
    let checked = within(
        REQUEST_DEADLINE,
        fetch_checked(&client, &ROBOTS, ROBOTS_AGENT, url, options, &no_pace, None),
    )
    .await
    .map_err(|error| {
        if error.is::<NabError>() {
            error
        } else {
            error.context("initial fetch failed")
        }
    })?;
    match checked {
        Checked::Fetched(response) => Ok(response),
        Checked::Skipped {
            url: target,
            reason: Reason::Disallowed,
        } => anyhow::bail!(
            "{target} is disallowed by robots.txt for {ROBOTS_AGENT}; not registering"
        ),
        Checked::Skipped { url: target, .. } => anyhow::bail!(
            "robots.txt for {target} could not be fetched, so it is not registered; try again later"
        ),
    }
}

#[cfg(test)]
mod persist_tests;
#[cfg(test)]
mod repair_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::types::WatchOptions;
    use tempfile::TempDir;
    use time::OffsetDateTime;

    // MIK-11450.UPB.7 (PR 569): a poll's requests are paced through the
    // process-wide pacer, so two requests to one domain are an interval apart
    // (200 ms, `SHARED_PACE` in src/rate_limit.rs; the bound here is lower to
    // leave room for the clock). Fails when `paced` stops pacing (one-line
    // revert: its body becomes `Box::pin(async {})`).
    #[tokio::test]
    async fn a_polls_requests_to_one_domain_are_paced() {
        let hop = url::Url::parse("https://poller-pacing.test/robots.txt").expect("a URL");
        paced(&hop).await;
        let started = std::time::Instant::now();
        paced(&hop).await;
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(150),
            "the second request to one domain was not delayed: {:?}",
            started.elapsed()
        );
    }

    // The handlers return what a poll owes (see `Polled`) and take no
    // directory; these settle a saved poll, as the manager does, so the older
    // tests see the committed result and marker.
    fn handle_robots_skip(
        watch: Watch,
        url: &str,
        reason: Reason,
        _dir: &std::path::Path,
    ) -> PollResult {
        super::handle_robots_skip(watch, url, reason)
            .settle(Ok(Written::Saved))
            .0
    }

    fn handle_fetch_error(watch: Watch, error: String, _dir: &std::path::Path) -> PollResult {
        super::handle_fetch_error(watch, error)
            .settle(Ok(Written::Saved))
            .0
    }

    fn handle_backoff(watch: Watch, status: u16, _dir: &std::path::Path) -> PollResult {
        super::handle_backoff(watch, status)
            .settle(Ok(Written::Saved))
            .0
    }

    fn handle_not_modified(watch: Watch, _dir: &std::path::Path) -> PollResult {
        super::handle_not_modified(watch)
            .settle(Ok(Written::Saved))
            .0
    }

    #[test]
    fn no_status_but_a_success_reads_its_body() {
        for code in [304_u16, 404, 410, 429, 500, 503] {
            let status = StatusCode::from_u16(code).unwrap();
            assert!(status_alone_decides(status), "{code}: its body is not read");
        }
        for code in [200_u16, 204] {
            let status = StatusCode::from_u16(code).unwrap();
            assert!(
                !status_alone_decides(status),
                "{code}: the body is the page"
            );
        }
    }
    fn tmp_watch(id: &str, url: &str) -> (Watch, TempDir, TempDir) {
        let storage = tempfile::tempdir().unwrap();
        let snaps = tempfile::tempdir().unwrap();
        let watch = Watch {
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
        };
        (watch, storage, snaps)
    }

    #[test]
    fn a_response_that_is_not_the_whole_page_is_not_taken() {
        let response =
            |status: u16, truncated: bool, headers: Vec<(String, String)>| SafeFetchResponse {
                status: StatusCode::from_u16(status).unwrap(),
                version: reqwest::Version::HTTP_11,
                url: url::Url::parse("https://x.test/").unwrap(),
                content_type: "text/html".into(),
                headers,
                body: bytes::Bytes::from_static(b"x"),
                truncated,
                redirect_count: 0,
            };
        assert!(incomplete_reason(&response(200, false, vec![])).is_none());
        let cut = incomplete_reason(&response(200, true, vec![])).unwrap();
        assert!(cut.contains("larger than"), "{cut}");
        let range = vec![("content-range".to_owned(), "bytes 0-0/10".to_owned())];
        assert!(incomplete_reason(&response(206, false, range)).is_some());
        assert!(incomplete_reason(&response(206, false, vec![])).is_some());
    }

    #[tokio::test]
    async fn one_deadline_covers_the_whole_request() {
        let started = std::time::Instant::now();
        let error = within(Duration::from_millis(50), async {
            tokio::time::sleep(Duration::from_millis(600)).await;
            Ok(1)
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error:#}");
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn a_non_text_validator_is_not_stored() {
        let headers = vec![
            ("etag".to_owned(), "<binary>".to_owned()),
            ("last-modified".to_owned(), "Tue".to_owned()),
        ];
        assert_eq!(header_value(&headers, "etag"), None);
        assert_eq!(
            header_value(&headers, "last-modified"),
            Some("Tue".to_owned())
        );
    }

    #[test]
    fn a_disallowed_poll_is_reported_once_and_then_quiet() {
        let url = "https://x.test/private";
        let (watch, storage, _snaps) = tmp_watch("robots01", url);
        let first = handle_robots_skip(watch, url, Reason::Disallowed, storage.path());
        match &first.event {
            WatchEvent::Error { error, .. } => {
                assert!(error.contains("robots.txt"), "{error}");
                assert!(error.contains(url), "the report names the URL: {error}");
            }
            other => panic!("expected an error event, got {other:?}"),
        }
        // A skip is not a failure: no error count, no back-off, a check on record.
        assert_eq!(first.updated_watch.consecutive_errors, 0);
        assert_eq!(first.updated_watch.interval_secs, 3600);
        assert!(first.updated_watch.last_check_at.is_some());

        let second =
            handle_robots_skip(first.updated_watch, url, Reason::Disallowed, storage.path());
        assert!(
            matches!(second.event, WatchEvent::Checked { changed: false, .. }),
            "{:?}",
            second.event
        );
    }

    #[test]
    fn an_unreachable_robots_txt_is_reported_every_time() {
        let url = "https://x.test/page";
        let (watch, storage, _snaps) = tmp_watch("robots02", url);
        let first = handle_robots_skip(watch, url, Reason::Unreachable, storage.path());
        let second = handle_robots_skip(
            first.updated_watch,
            url,
            Reason::Unreachable,
            storage.path(),
        );
        for event in [&first.event, &second.event] {
            match event {
                WatchEvent::Error { error, .. } => {
                    assert!(error.contains("unreachable"), "{error}");
                }
                other => panic!("expected an error event, got {other:?}"),
            }
        }
        assert_eq!(second.updated_watch.consecutive_errors, 0);
    }

    #[test]
    fn a_failed_poll_clears_the_disallowed_marker() {
        let url = "https://x.test/private";
        let (watch, storage, _snaps) = tmp_watch("robots03", url);
        let first = handle_robots_skip(watch, url, Reason::Disallowed, storage.path());
        assert!(matches!(first.event, WatchEvent::Error { .. }));
        let failed = handle_fetch_error(first.updated_watch, "boom".into(), storage.path());
        let again = handle_robots_skip(
            failed.updated_watch,
            url,
            Reason::Disallowed,
            storage.path(),
        );
        assert!(
            matches!(again.event, WatchEvent::Error { .. }),
            "reported anew after an outcome that was not a disallowed skip: {:?}",
            again.event
        );
    }

    #[test]
    fn an_unreachable_skip_clears_the_disallowed_marker() {
        let url = "https://x.test/private";
        let (watch, storage, _snaps) = tmp_watch("robots04", url);
        let first = handle_robots_skip(watch, url, Reason::Disallowed, storage.path());
        let outage = handle_robots_skip(
            first.updated_watch,
            url,
            Reason::Unreachable,
            storage.path(),
        );
        let again = handle_robots_skip(
            outage.updated_watch,
            url,
            Reason::Disallowed,
            storage.path(),
        );
        assert!(
            matches!(again.event, WatchEvent::Error { .. }),
            "{:?}",
            again.event
        );
    }

    #[test]
    fn a_deleted_watch_leaves_no_marker_behind() {
        let url = "https://x.test/private";
        let (watch, storage, _snaps) = tmp_watch("robots05", url);
        let first = handle_robots_skip(watch, url, Reason::Disallowed, storage.path());
        forget_watch(&first.updated_watch.id);
        let again =
            handle_robots_skip(first.updated_watch, url, Reason::Disallowed, storage.path());
        assert!(
            matches!(again.event, WatchEvent::Error { .. }),
            "{:?}",
            again.event
        );
    }

    #[test]
    fn adaptive_backoff_doubles_interval() {
        // GIVEN: watch with 1h interval
        let (watch, storage, _snaps) = tmp_watch("backoff01", "https://x.com");
        let original_interval = watch.interval_secs;
        // WHEN: 429 received
        let result = handle_backoff(watch, 429, storage.path());
        // THEN: interval doubled
        assert_eq!(result.updated_watch.interval_secs, original_interval * 2);
        assert!(matches!(result.event, WatchEvent::Error { .. }));
    }

    #[test]
    fn adaptive_backoff_capped_at_24h() {
        // GIVEN: watch already at near-max interval
        let (mut watch, storage, _snaps) = tmp_watch("backoff02", "https://x.com");
        watch.interval_secs = 50_000; // > 24h after doubling
        // WHEN
        let result = handle_backoff(watch, 429, storage.path());
        // THEN: capped at 24h
        assert_eq!(result.updated_watch.interval_secs, MAX_BACKOFF_SECS);
    }

    #[test]
    fn mute_after_five_consecutive_errors() {
        // GIVEN: watch with 4 prior consecutive errors
        let (mut watch, storage, _snaps) = tmp_watch("mute0001", "https://x.com");
        watch.consecutive_errors = 4;
        // WHEN: 5th error
        let result = handle_fetch_error(watch, "connection refused".into(), storage.path());
        // THEN: muted (interval_secs = 0)
        assert_eq!(result.updated_watch.interval_secs, 0);
    }

    #[test]
    fn not_modified_does_not_change_content() {
        // GIVEN
        let (watch, storage, _snaps) = tmp_watch("nm000001", "https://x.com");
        // WHEN: 304
        let result = handle_not_modified(watch, storage.path());
        // THEN: no change event
        assert!(matches!(
            result.event,
            WatchEvent::Checked { changed: false, .. }
        ));
        assert!(result.updated_watch.last_check_at.is_some());
    }
}
