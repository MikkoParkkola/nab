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
