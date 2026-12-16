//! MIK-11381 WAT.3: vetting the name of a URL does not block the async runtime.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::*;

/// RED: fails on main (the lookup runs on the runtime's only thread, so the
/// ticker task does not run while it lasts).
#[tokio::test]
async fn a_slow_lookup_does_not_stall_the_runtime() {
    // A private answer: the request ends at the check, with one lookup made.
    let answers = vec!["10.9.8.7".parse().unwrap()];
    let lookups =
        ssrf::test_lookup::register("slow-lookup.test", Duration::from_millis(1500), answers);
    let client =
        AcceleratedClient::new_guarded(SsrfPolicy::deny_all(), Redirects::Follow, &Route::Direct)
            .unwrap();
    let ticks = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&ticks);
    let ticker = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            counted.fetch_add(1, Ordering::SeqCst);
        }
    });

    let result = client
        .request_safe("http://slow-lookup.test/", SafeRequestOptions::default())
        .await;
    ticker.abort();

    assert!(result.is_err(), "a private answer must be refused");
    assert_eq!(lookups.load(Ordering::SeqCst), 1, "lookups of the name");
    let ticks = ticks.load(Ordering::SeqCst);
    assert!(
        ticks >= 10,
        "the runtime ran {ticks} ticks during a 1.5 s lookup"
    );
}

/// A lookup that outlasts its deadline ends the wait and is refused.
#[tokio::test]
async fn a_lookup_past_its_deadline_is_refused() {
    let answers = vec!["93.184.216.34".parse().unwrap()];
    ssrf::test_lookup::register("stuck-lookup.test", Duration::from_millis(400), answers);
    let lookup = PreLookup::default();
    let url = Url::parse("http://stuck-lookup.test/").unwrap();

    let started = std::time::Instant::now();
    lookup.prepare_within(&url, Duration::from_millis(50)).await;

    assert!(started.elapsed() < Duration::from_millis(300), "waited");
    let error = lookup.take("stuck-lookup.test", 80).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
}

/// The check runs on the one answer that was looked up: that address comes
/// back as the one to pin the connection to, and the name is not asked twice.
#[tokio::test]
async fn the_checked_answer_is_the_one_looked_up_once() {
    let answers = vec!["93.184.216.34".parse().unwrap()];
    let lookups = ssrf::test_lookup::register("once-lookup.test", Duration::ZERO, answers);
    let client =
        AcceleratedClient::new_guarded(SsrfPolicy::deny_all(), Redirects::Follow, &Route::Direct)
            .unwrap();
    let lookup = PreLookup::default();
    let url = Url::parse("http://once-lookup.test/").unwrap();

    lookup.prepare(&url).await;
    let pinned = client
        .validate_first_url_with(&url, &SsrfPolicy::deny_all(), Some(&lookup))
        .unwrap();

    assert_eq!(pinned, "93.184.216.34:80".parse().unwrap());
    assert_eq!(lookups.load(Ordering::SeqCst), 1, "lookups of the name");
}
