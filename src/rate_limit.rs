// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Per-domain rate limiter for concurrent HTTP fetching.
//!
//! Enforces a minimum delay between consecutive requests to the same domain,
//! preventing rate-limit errors while maximising throughput across different
//! domains.
//!
//! # Example
//!
//! ```rust
//! use std::time::Duration;
//! use nab::rate_limit::DomainRateLimiter;
//!
//! # async fn example() {
//! let limiter = DomainRateLimiter::new(Duration::from_millis(500));
//!
//! // First request to example.com proceeds immediately.
//! limiter.wait("example.com").await;
//!
//! // Second request to example.com waits ~500ms.
//! limiter.wait("example.com").await;
//!
//! // Request to other.com proceeds immediately (different domain).
//! limiter.wait("other.com").await;
//! # }
//! ```

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

/// The minimum time between two requests to one domain for the automated
/// callers that share [`shared_domain_pacer`]: the same 200 ms `nab fetch
/// --batch` uses.
const SHARED_PACE: Duration = Duration::from_millis(200);

/// The most domains the limiter keeps before it first drops the ones whose
/// interval has already passed (they constrain nothing). The check repeats
/// each time the map has doubled since the last one, so a run of busy domains
/// costs one scan per doubling, not one per request.
const REMEMBERED_DOMAINS: usize = 1024;

/// The one pacer every long-running automated caller in this process shares:
/// the MCP `fetch_batch` tool and the watch poller (the `nab-mcp` server runs
/// both, so separate pacers would let a batch and a poll hit one origin
/// together). `nab fetch --batch` keeps its own per-run limiter.
pub fn shared_domain_pacer() -> &'static DomainRateLimiter {
    static PACER: LazyLock<DomainRateLimiter> =
        LazyLock::new(|| DomainRateLimiter::new(SHARED_PACE));
    &PACER
}

/// A rate limiter that enforces a minimum interval between requests to the
/// same domain.
///
/// Thread-safe and designed for use with `tokio::spawn`.  Different domains
/// are independent — only requests to the *same* domain are throttled.
pub struct DomainRateLimiter {
    min_interval: Duration,
    domains: std::sync::Mutex<Domains>,
}

/// One domain's mutex, holding the time of its last actual admission.
type Admission = Arc<Mutex<Option<Instant>>>;

/// The domains the limiter knows, and the size at which the map is next
/// cleaned. The map lock is held only to fetch or create an entry, never
/// across a sleep.
struct Domains {
    by_name: HashMap<String, Admission>,
    prune_at: usize,
}

impl Domains {
    #[cfg(test)]
    fn len(&self) -> usize {
        self.by_name.len()
    }
}

impl DomainRateLimiter {
    /// Create a new limiter with the given minimum interval between
    /// same-domain requests.
    #[must_use]
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            domains: std::sync::Mutex::new(Domains {
                by_name: HashMap::new(),
                prune_at: REMEMBERED_DOMAINS,
            }),
        }
    }

    /// Wait until the rate limit allows a request to `domain`.
    ///
    /// A waiter takes its domain's mutex, sleeps until one interval after the
    /// last request that was really admitted, records the time it was
    /// admitted at, and releases. So concurrent waits on one domain are
    /// released an interval apart whenever they wake (a late wake-up cannot
    /// bunch them), a waiter that is cancelled leaves nothing charged, and
    /// another domain never waits for this one. The first request to a
    /// domain proceeds at once. The domain is compared in lower case without
    /// one trailing dot.
    pub async fn wait(&self, domain: &str) {
        let key = domain.to_ascii_lowercase();
        let key = key.strip_suffix('.').unwrap_or(&key).to_owned();
        let admission = self.admission_of(key);
        let mut last = admission.lock().await;
        if let Some(previous) = *last {
            tokio::time::sleep_until(previous + self.min_interval).await;
        }
        *last = Some(Instant::now());
    }

    /// The domain's entry, made if it is new. A domain whose interval has
    /// passed and that nobody waits on constrains nothing: a process-wide
    /// limiter does not keep every domain it ever saw.
    fn admission_of(&self, key: String) -> Admission {
        let mut domains = self
            .domains
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if domains.by_name.len() >= domains.prune_at {
            let (now, interval) = (Instant::now(), self.min_interval);
            domains.by_name.retain(|_, entry| {
                // Held by a waiter, or admitted within the interval: keep.
                if Arc::strong_count(entry) > 1 {
                    return true;
                }
                match entry.try_lock() {
                    Ok(last) => last.is_some_and(|at| at + interval > now),
                    Err(_) => true,
                }
            });
            domains.prune_at = (domains.by_name.len() * 2).max(REMEMBERED_DOMAINS);
        }
        Arc::clone(domains.by_name.entry(key).or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A waiter that is cancelled (a request dropped, a timeout) must leave no
    /// charge on its domain: the next one is admitted one interval after the
    /// last admission that really happened, not two.
    #[tokio::test(start_paused = true)]
    async fn a_cancelled_waiter_does_not_delay_the_next_one_beyond_one_interval() {
        let limiter = DomainRateLimiter::new(Duration::from_millis(100));
        let start = tokio::time::Instant::now();
        limiter.wait("cancel.test").await;
        // Gives up after 10 ms, while it is still waiting for its slot.
        let gave_up =
            tokio::time::timeout(Duration::from_millis(10), limiter.wait("cancel.test")).await;
        assert!(
            gave_up.is_err(),
            "the second waiter should still be waiting"
        );
        limiter.wait("cancel.test").await;
        let waited = tokio::time::Instant::now() - start;
        assert!(waited >= Duration::from_millis(100), "no pace: {waited:?}");
        assert!(
            waited <= Duration::from_millis(110),
            "the cancelled waiter's slot was still charged: {waited:?}"
        );
    }

    /// When the runtime wakes the waiters late, each admission is still an
    /// interval after the previous real one.
    #[tokio::test(start_paused = true)]
    async fn waiters_that_wake_late_are_still_an_interval_apart() {
        let limiter = std::sync::Arc::new(DomainRateLimiter::new(Duration::from_millis(100)));
        limiter.wait("late.test").await;
        let handles: Vec<_> = (0..3)
            .map(|_| {
                let limiter = std::sync::Arc::clone(&limiter);
                tokio::spawn(async move {
                    limiter.wait("late.test").await;
                    tokio::time::Instant::now()
                })
            })
            .collect();
        // Let the three start waiting, then jump the clock far past all their
        // slots at once: a late wake-up.
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(1)).await;
        let mut released = Vec::new();
        for handle in handles {
            released.push(handle.await.unwrap());
        }
        released.sort();
        for pair in released.windows(2) {
            assert!(
                pair[1] - pair[0] >= Duration::from_millis(100),
                "two late waiters released together: {:?}",
                pair[1] - pair[0]
            );
        }
    }

    #[tokio::test]
    async fn a_long_run_does_not_remember_every_domain() {
        let limiter = DomainRateLimiter::new(Duration::ZERO);
        for n in 0..(REMEMBERED_DOMAINS * 3) {
            limiter.wait(&format!("host{n}.test")).await;
        }
        // The prune is amortised: the map may reach twice the cap before it
        // is cleaned, never more.
        assert!(limiter.domains.lock().unwrap().len() <= 2 * REMEMBERED_DOMAINS);
    }

    #[tokio::test]
    async fn domains_seen_within_one_interval_are_neither_dropped_nor_delayed() {
        let limiter = DomainRateLimiter::new(Duration::from_secs(3600));
        let start = Instant::now();
        for n in 0..(REMEMBERED_DOMAINS * 2) {
            limiter.wait(&format!("host{n}.test")).await;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "a new domain waited"
        );
        assert_eq!(
            limiter.domains.lock().unwrap().len(),
            REMEMBERED_DOMAINS * 2
        );
    }

    #[tokio::test]
    async fn concurrent_waits_on_one_domain_are_released_an_interval_apart() {
        let limiter = std::sync::Arc::new(DomainRateLimiter::new(Duration::from_millis(60)));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let limiter = std::sync::Arc::clone(&limiter);
                tokio::spawn(async move {
                    limiter.wait("one.test").await;
                    Instant::now()
                })
            })
            .collect();
        let mut released = Vec::new();
        for handle in handles {
            released.push(handle.await.unwrap());
        }
        released.sort();
        for pair in released.windows(2) {
            assert!(
                pair[1] - pair[0] >= Duration::from_millis(45),
                "two waits released together: {:?}",
                pair[1] - pair[0]
            );
        }
    }

    #[tokio::test]
    async fn a_name_with_another_case_or_a_trailing_dot_is_the_same_domain() {
        let limiter = DomainRateLimiter::new(Duration::from_millis(100));
        limiter.wait("Host.test").await;
        let start = Instant::now();
        limiter.wait("host.test.").await;
        assert!(start.elapsed() >= Duration::from_millis(80));
    }

    #[tokio::test]
    async fn the_shared_pacer_is_one_pacer_and_paces_a_domain() {
        assert!(std::ptr::eq(shared_domain_pacer(), shared_domain_pacer()));
        let start = Instant::now();
        shared_domain_pacer().wait("shared-pacer.test").await;
        shared_domain_pacer().wait("shared-pacer.test").await;
        assert!(start.elapsed() >= Duration::from_millis(150));
    }

    #[tokio::test]
    async fn first_request_proceeds_immediately() {
        let limiter = DomainRateLimiter::new(Duration::from_secs(10));
        let start = Instant::now();
        limiter.wait("example.com").await;
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn second_request_to_same_domain_is_delayed() {
        let limiter = DomainRateLimiter::new(Duration::from_millis(100));
        limiter.wait("example.com").await;

        let start = Instant::now();
        limiter.wait("example.com").await;
        assert!(start.elapsed() >= Duration::from_millis(80));
    }

    #[tokio::test]
    async fn different_domains_are_independent() {
        let limiter = DomainRateLimiter::new(Duration::from_secs(10));
        limiter.wait("a.com").await;

        let start = Instant::now();
        limiter.wait("b.com").await;
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn delay_expires_after_interval() {
        let limiter = DomainRateLimiter::new(Duration::from_millis(50));
        limiter.wait("example.com").await;

        tokio::time::sleep(Duration::from_millis(60)).await;

        let start = Instant::now();
        limiter.wait("example.com").await;
        assert!(start.elapsed() < Duration::from_millis(20));
    }
}
