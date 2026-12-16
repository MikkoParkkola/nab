//! MIK-11381 WAT.3: vetting the name of a URL does not block the async runtime.

use std::time::Duration;

use super::*;

/// Waits until the gated lookup has started, at most 2 s.
async fn until_started(gate: &ssrf::test_lookup::Gate) {
    for _ in 0..200 {
        if gate.started() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// RED: fails on main (the lookup runs on the runtime's only thread, so the
/// timer below cannot fire until the lookup has ended).
#[tokio::test]
async fn a_slow_lookup_does_not_stall_the_runtime() {
    // A private answer: the request ends at the check.
    let private = vec!["10.9.8.7".parse().unwrap()];
    let gate = ssrf::test_lookup::register_gated("slow-lookup.test", private);
    let client =
        AcceleratedClient::new_guarded(SsrfPolicy::deny_all(), Redirects::Follow, &Route::Direct)
            .unwrap();
    let request = client.request_safe("http://slow-lookup.test/", SafeRequestOptions::default());
    let meanwhile = async {
        until_started(&gate).await;
        // Another task on this runtime gets its turn while the lookup waits.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let still_waiting = !gate.finished();
        gate.release();
        still_waiting
    };
    let (result, still_waiting) = tokio::join!(request, meanwhile);
    assert!(
        still_waiting,
        "the lookup had ended before another task ran"
    );
    assert!(result.is_err(), "a private answer must be refused");
}
