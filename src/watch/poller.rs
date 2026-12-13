//! Background HTTP polling for due watches.
//!
//! `poll_one` fetches a single watch URL with conditional-GET headers,
//! compares the body hash to the previous snapshot, and updates state accordingly.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use reqwest::StatusCode;
use time::OffsetDateTime;
use tokio::sync::Semaphore;
use tracing::{info, warn};

use super::diff::{diff_summary, extract_content, sha256_hex};
use super::storage::{prune_snapshots, save_snapshot_body, save_watch};
use super::types::{Watch, WatchEvent, WatchId, WatchSnapshot};
use crate::robots::{Hooks, Hop, Reason, RobotsCache, Sent, send_checked};

/// Most redirects a poll follows.
const MAX_REDIRECTS: usize = 5;

/// Maximum concurrency for parallel polls.
const MAX_CONCURRENT_POLLS: usize = 8;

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
/// Returns one `PollResult` per watch.
pub async fn poll_batch(
    due: Vec<Watch>,
    storage_dir: &std::path::Path,
    snapshot_dir: &std::path::Path,
) -> Vec<PollResult> {
    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_POLLS));
    let storage_dir = storage_dir.to_owned();
    let snapshot_dir = snapshot_dir.to_owned();

    let futures: Vec<_> = due
        .into_iter()
        .map(|watch| {
            let sem = Arc::clone(&sem);
            let storage_dir = storage_dir.clone();
            let snapshot_dir = snapshot_dir.clone();
            async move {
                let _permit = sem.acquire().await.expect("semaphore not closed");
                poll_one(watch, &storage_dir, &snapshot_dir).await
            }
        })
        .collect();

    futures::future::join_all(futures).await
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
    let client = build_watch_client();
    let result = fetch_with_conditional_get(&client, &watch).await;

    match result {
        Err(e) => handle_fetch_error(watch, format!("{e:#}"), storage_dir),
        Ok(FetchOutcome::Skipped { url, reason }) => {
            handle_robots_skip(watch, &url, reason, storage_dir)
        }
        Ok(outcome) => {
            DISALLOWED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&watch.id);
            match outcome {
                FetchOutcome::NotModified => handle_not_modified(watch, storage_dir),
                FetchOutcome::Backoff { status } => handle_backoff(watch, status, storage_dir),
                FetchOutcome::Body {
                    body,
                    etag,
                    last_modified,
                } => handle_body(watch, &body, etag, last_modified, storage_dir, snapshot_dir),
                FetchOutcome::Skipped { .. } => unreachable!("handled above"),
            }
        }
    }
}

/// Forget the disallowed marker of a watch that no longer exists.
// RED stub: nothing is forgotten yet.
pub(super) fn forget_watch(_id: &WatchId) {}

/// A poll robots.txt kept from requesting `url`. Not an error: no error
/// count, no back-off. The first disallowed poll is reported as an event;
/// the polls after it, while still disallowed, are quiet checks. An
/// unreachable robots.txt is reported every time, as it may clear.
fn handle_robots_skip(
    mut watch: Watch,
    url: &str,
    reason: Reason,
    storage_dir: &std::path::Path,
) -> PollResult {
    watch.last_check_at = Some(OffsetDateTime::now_utc());
    let _ = save_watch(storage_dir, &watch);
    let first = reason != Reason::Disallowed
        || DISALLOWED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(watch.id.clone());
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
    PollResult {
        id: watch.id.clone(),
        event,
        updated_watch: watch,
    }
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

async fn fetch_with_conditional_get(
    client: &reqwest::Client,
    watch: &Watch,
) -> anyhow::Result<FetchOutcome> {
    // The URL is refused up front with the SSRF message; the client's resolver
    // covers each connection, and `vet_hop` each redirect target (MIK-11358).
    let guard = watch_guard();
    guard.check_url_str(&watch.url)?;
    let build = |target: &str, _hop: Hop| {
        let mut req = client.get(target);
        if let Some(etag) = &watch.last_etag {
            req = req.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        if let Some(lm) = &watch.last_last_modified {
            req = req.header(reqwest::header::IF_MODIFIED_SINCE, lm);
        }
        req
    };
    let sent = send_checked(
        &ROBOTS,
        ROBOTS_AGENT,
        client,
        &watch.url,
        MAX_REDIRECTS,
        build,
        Hooks {
            pace: |_| async {},
            vet: |next: &str| vet_hop(&guard, next),
        },
    )
    .await;
    let resp = match sent {
        Sent::Response(resp) => resp,
        Sent::Skipped { url, reason } => return Ok(FetchOutcome::Skipped { url, reason }),
        Sent::Failed(e) => return Err(e.context("HTTP request failed")),
    };
    let status = resp.status();

    if status == StatusCode::NOT_MODIFIED {
        return Ok(FetchOutcome::NotModified);
    }

    if matches!(status.as_u16(), 429 | 503) {
        return Ok(FetchOutcome::Backoff {
            status: status.as_u16(),
        });
    }

    if !status.is_success() {
        anyhow::bail!("HTTP {status}");
    }

    let etag = header_str(resp.headers(), reqwest::header::ETAG);
    let last_modified = header_str(resp.headers(), reqwest::header::LAST_MODIFIED);
    let body = resp.bytes().await.context("read body")?;

    Ok(FetchOutcome::Body {
        body,
        etag,
        last_modified,
    })
}

fn header_str(
    headers: &reqwest::header::HeaderMap,
    name: reqwest::header::HeaderName,
) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned)
}

// ─── Outcome handlers ─────────────────────────────────────────────────────────

fn handle_fetch_error(
    mut watch: Watch,
    error: String,
    storage_dir: &std::path::Path,
) -> PollResult {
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

    let _ = save_watch(storage_dir, &watch);

    let event = WatchEvent::Error {
        id: watch.id.clone(),
        error,
    };
    PollResult {
        id: watch.id.clone(),
        event,
        updated_watch: watch,
    }
}

fn handle_not_modified(mut watch: Watch, storage_dir: &std::path::Path) -> PollResult {
    info!(id = %watch.id, url = %watch.url, "304 Not Modified");
    watch.consecutive_errors = 0;
    watch.last_check_at = Some(OffsetDateTime::now_utc());
    let _ = save_watch(storage_dir, &watch);

    let event = WatchEvent::Checked {
        id: watch.id.clone(),
        changed: false,
    };
    PollResult {
        id: watch.id.clone(),
        event,
        updated_watch: watch,
    }
}

fn handle_backoff(mut watch: Watch, status: u16, storage_dir: &std::path::Path) -> PollResult {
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
    let _ = save_watch(storage_dir, &watch);

    let event = WatchEvent::Error {
        id: watch.id.clone(),
        error: format!("HTTP {status} — interval backed off to {new_interval}s"),
    };
    PollResult {
        id: watch.id.clone(),
        event,
        updated_watch: watch,
    }
}

fn handle_body(
    mut watch: Watch,
    body: &bytes::Bytes,
    etag: Option<String>,
    last_modified: Option<String>,
    storage_dir: &std::path::Path,
    snapshot_dir: &std::path::Path,
) -> PollResult {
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
        let old_content = watch
            .snapshots
            .first()
            .and_then(|s| super::storage::load_snapshot_body(snapshot_dir, &s.sha256))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();

        let summary = diff_summary(&old_content, &content);

        let snap = WatchSnapshot {
            sha256: new_hash.clone(),
            captured_at: now,
            size: body.len(),
        };

        // Prepend so index 0 is always the latest.
        watch.snapshots.insert(0, snap);

        if let Err(e) = save_snapshot_body(snapshot_dir, &new_hash, content.as_bytes()) {
            warn!(id = %watch.id, error = %e, "Failed to save snapshot body");
        }

        // Prune old snapshots.
        prune_snapshots(&mut watch.snapshots, watch.options.max_snapshots);

        watch.last_change_at = Some(now);
        info!(id = %watch.id, url = %watch.url, %summary, "Content changed");

        let _ = save_watch(storage_dir, &watch);

        let event = WatchEvent::Changed {
            id: watch.id.clone(),
            summary,
        };
        PollResult {
            id: watch.id.clone(),
            event,
            updated_watch: watch,
        }
    } else {
        let _ = save_watch(storage_dir, &watch);
        let event = WatchEvent::Checked {
            id: watch.id.clone(),
            changed: false,
        };
        PollResult {
            id: watch.id.clone(),
            event,
            updated_watch: watch,
        }
    }
}

// ─── HTTP client ──────────────────────────────────────────────────────────────

/// Whether a redirect target passes the SSRF guard.
fn vet_hop(guard: &crate::http_client::SsrfGuard, next: &str) -> anyhow::Result<()> {
    guard.check_hop(&url::Url::parse(next)?)?;
    Ok(())
}

/// A plain GET for registering a watch, through the same checks as a poll:
/// the SSRF guard, redirects one hop at a time, and robots.txt. A URL (or
/// redirect target) robots.txt keeps the watcher from is refused with the
/// reason.
pub(super) async fn registration_get(url: &str) -> anyhow::Result<reqwest::Response> {
    let guard = watch_guard();
    guard.check_url_str(url)?;
    let client = build_watch_client();
    let sent = send_checked(
        &ROBOTS,
        ROBOTS_AGENT,
        &client,
        url,
        MAX_REDIRECTS,
        |target, _hop| client.get(target),
        Hooks {
            pace: |_| async {},
            vet: |next: &str| vet_hop(&guard, next),
        },
    )
    .await;
    match sent {
        Sent::Response(response) => Ok(response),
        Sent::Skipped {
            url: target,
            reason: Reason::Disallowed,
        } => anyhow::bail!(
            "{target} is disallowed by robots.txt for {ROBOTS_AGENT}; not registering"
        ),
        Sent::Skipped { url: target, .. } => anyhow::bail!(
            "robots.txt for {target} could not be fetched, so it is not registered; try again later"
        ),
        Sent::Failed(e) => Err(e),
    }
}

fn build_watch_client() -> reqwest::Client {
    let builder = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .user_agent(WATCH_USER_AGENT)
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10));
    // The guard vets every connection; redirects are `send_checked`'s job,
    // so each target is vetted and its robots.txt read before the request.
    watch_guard()
        .apply(builder)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("watch client builder should not fail with these settings")
}

/// The guard every watch fetch uses.
pub(super) fn watch_guard() -> crate::http_client::SsrfGuard {
    crate::http_client::SsrfGuard::new(
        crate::ssrf::SsrfPolicy::from_env(),
        &crate::http_client::Route::Environment,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::types::WatchOptions;
    use tempfile::TempDir;
    use time::OffsetDateTime;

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
                    assert!(error.contains("unreachable"), "{error}")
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
