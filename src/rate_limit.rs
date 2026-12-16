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
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

/// The minimum time between two requests to one domain for the automated
/// callers that share [`shared_domain_pacer`]: the same 200 ms `nab fetch
/// --batch` uses.
const SHARED_PACE: Duration = Duration::from_millis(200);

/// The most domains the limiter remembers before it drops the ones whose
/// interval has already passed (they constrain nothing).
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
    last_request: Mutex<HashMap<String, Instant>>,
}

impl DomainRateLimiter {
    /// Create a new limiter with the given minimum interval between
    /// same-domain requests.
    #[must_use]
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_request: Mutex::new(HashMap::new()),
        }
    }

    /// Wait until the rate limit allows a request to `domain`.
    ///
    /// If this is the first request to `domain`, returns immediately.
    /// Otherwise, sleeps until `min_interval` has elapsed since the last
    /// request to the same domain.
    pub async fn wait(&self, domain: &str) {
        let sleep_duration = {
            let mut map = self.last_request.lock().await;
            let now = Instant::now();
            // A domain whose interval has passed constrains nothing: a
            // process-wide limiter does not keep every domain it ever saw.
            if map.len() >= REMEMBERED_DOMAINS {
                map.retain(|_, last| *last + self.min_interval > now);
            }

            if let Some(last) = map.get(domain) {
                let elapsed = now.duration_since(*last);
                if elapsed < self.min_interval {
                    let wait = self.min_interval.saturating_sub(elapsed);
                    // Update the timestamp to when we'll actually send.
                    map.insert(domain.to_owned(), now + wait);
                    Some(wait)
                } else {
                    map.insert(domain.to_owned(), now);
                    None
                }
            } else {
                map.insert(domain.to_owned(), now);
                None
            }
        };

        if let Some(d) = sleep_duration {
            tokio::time::sleep(d).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_long_run_does_not_remember_every_domain() {
        let limiter = DomainRateLimiter::new(Duration::ZERO);
        for n in 0..(REMEMBERED_DOMAINS * 3) {
            limiter.wait(&format!("host{n}.test")).await;
        }
        // The prune is amortised: the map may reach twice the cap before it
        // is cleaned, never more.
        assert!(limiter.last_request.lock().await.len() <= 2 * REMEMBERED_DOMAINS);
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
            limiter.last_request.lock().await.len(),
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
