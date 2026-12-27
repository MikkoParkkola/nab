// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11381 WAT.3: vetting the name of a URL does not block the async
//! runtime, is bounded, and the address checked is the address dialled.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::*;

fn client() -> AcceleratedClient {
    AcceleratedClient::new_guarded(SsrfPolicy::deny_all(), Redirects::Follow, &Route::Direct)
        .unwrap()
}

fn public() -> Vec<std::net::IpAddr> {
    vec!["93.184.216.34".parse().unwrap()]
}

/// Waits until `gate`'s lookup has started, at most 2 s.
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
    let gate =
        ssrf::test_lookup::register_gated("slow-lookup.test", vec!["10.9.8.7".parse().unwrap()]);
    let client = client();
    let request = client.request_safe("http://slow-lookup.test/", SafeRequestOptions::default());
    let meanwhile = async {
        until_started(&gate).await;
        let started = gate.started();
        // Another task on this runtime gets its turn while the lookup waits.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let still_waiting = !gate.finished();
        gate.release();
        (started, still_waiting)
    };
    let (result, (started, still_waiting)) = tokio::join!(request, meanwhile);
    assert!(started, "the lookup never started");
    assert!(
        still_waiting,
        "the lookup had ended before another task ran"
    );
    let Err(error) = result else {
        panic!("a private answer must be refused");
    };
    assert!(
        format!("{error:#}").contains("are in denied ranges"),
        "refused for another reason: {error:#}"
    );
}

/// A lookup that outlasts its deadline ends the wait and is refused.
#[tokio::test]
async fn a_lookup_past_its_deadline_is_refused() {
    ssrf::test_lookup::register("stuck-lookup.test", Duration::from_millis(400), public());
    let lookup = PreLookup::default();
    let url = Url::parse("http://stuck-lookup.test/").unwrap();

    let started = std::time::Instant::now();
    lookup.prepare_within(&url, Duration::from_millis(50)).await;

    assert!(started.elapsed() < Duration::from_millis(300), "waited");
    let error = lookup.take("stuck-lookup.test", 80).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
}

/// A timed-out lookup's late answer is discarded: it never reaches a later check.
#[tokio::test]
async fn a_late_answer_is_discarded() {
    let gate = ssrf::test_lookup::register_gated("late-lookup.test", public());
    let lookup = PreLookup::default();
    let url = Url::parse("http://late-lookup.test/").unwrap();

    lookup.prepare_within(&url, Duration::from_millis(50)).await;
    let first = lookup.take("late-lookup.test", 80).unwrap_err();
    assert_eq!(first.kind(), std::io::ErrorKind::TimedOut, "{first}");

    gate.release();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let late = lookup.take("late-lookup.test", 80).unwrap_err();
    assert!(
        late.to_string().contains("no lookup was prepared"),
        "{late}"
    );
}

/// With every permit held by a stuck lookup, a further request is refused at
/// the deadline and starts no thread.
#[tokio::test]
async fn with_every_permit_held_a_further_request_is_refused_at_the_deadline() {
    let pool = Arc::new(tokio::sync::Semaphore::new(1));
    let gate = ssrf::test_lookup::register_gated("held-lookup.test", public());
    let held = PreLookup::with_pool(Arc::clone(&pool));
    let held_url = Url::parse("http://held-lookup.test/").unwrap();
    held.prepare_within(&held_url, Duration::from_millis(50))
        .await;
    until_started(&gate).await;
    assert!(gate.started(), "the first lookup never started a thread");

    let lookups = ssrf::test_lookup::register("another-lookup.test", Duration::ZERO, public());
    let further = PreLookup::with_pool(Arc::clone(&pool));
    let url = Url::parse("http://another-lookup.test/").unwrap();
    let started = std::time::Instant::now();
    further
        .prepare_within(&url, Duration::from_millis(50))
        .await;

    assert!(started.elapsed() < Duration::from_millis(300), "waited");
    let error = further.take("another-lookup.test", 80).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
    assert_eq!(lookups.load(Ordering::SeqCst), 0, "a thread was started");
    gate.release();
}

/// The check runs on the one answer that was looked up: that address comes
/// back as the one to pin the connection to, and the name is not asked twice.
#[tokio::test]
async fn the_checked_answer_is_the_one_looked_up_once() {
    let lookups = ssrf::test_lookup::register("once-lookup.test", Duration::ZERO, public());
    let lookup = PreLookup::default();
    let url = Url::parse("http://once-lookup.test/").unwrap();

    lookup.prepare(&url).await;
    let pinned = client()
        .validate_first_url_with(&url, &SsrfPolicy::deny_all(), Some(&lookup))
        .unwrap();

    assert_eq!(pinned, "93.184.216.34:80".parse().unwrap());
    assert_eq!(lookups.load(Ordering::SeqCst), 1, "lookups of the name");
}

/// A production check with nothing prepared refuses; it never looks up on the
/// runtime thread.
#[tokio::test]
async fn a_production_check_with_an_empty_cell_refuses() {
    let lookups = ssrf::test_lookup::register("empty-cell.test", Duration::ZERO, public());
    let lookup = PreLookup::default();
    let url = Url::parse("http://empty-cell.test/").unwrap();

    let error = client()
        .validate_first_url_with(&url, &SsrfPolicy::deny_all(), Some(&lookup))
        .unwrap_err();

    assert!(
        error.to_string().contains("no lookup was prepared"),
        "{error}"
    );
    assert_eq!(lookups.load(Ordering::SeqCst), 0, "a lookup was made");
}

/// The async resolve HTTP/3 uses returns the address it checked, from one lookup.
#[tokio::test]
async fn the_async_resolve_returns_the_checked_address() {
    let lookups = ssrf::test_lookup::register("h3-once.test", Duration::ZERO, public());
    let addr = ssrf::resolve_and_validate_within(
        ssrf::lookup_pool(),
        "h3-once.test",
        443,
        &SsrfPolicy::deny_all(),
        ssrf::LOOKUP_DEADLINE,
    )
    .await
    .unwrap();
    assert_eq!(addr, "93.184.216.34:443".parse().unwrap());
    assert_eq!(lookups.load(Ordering::SeqCst), 1, "lookups of the name");
}

/// MIK-11450.UPB.5 (PR 573): a name lookup gets ten seconds. Fails when the
/// constant changes (one-line revert: `LOOKUP_DEADLINE` in src/ssrf.rs set to
/// `from_secs(5)`). The runtime-stall and one-lookup behaviour are pinned by
/// the tests above and below.
#[test]
fn a_name_lookup_gets_ten_seconds() {
    assert_eq!(ssrf::LOOKUP_DEADLINE, Duration::from_secs(10));
}

/// RED: fails on the code it follows (an IP literal waits for a lookup permit,
/// and with none free the wait ends in a timeout). A literal needs no lookup:
/// it is checked directly.
#[tokio::test]
async fn an_ip_literal_is_checked_without_a_lookup_permit() {
    let no_permits = Arc::new(tokio::sync::Semaphore::new(0));
    let deadline = Duration::from_millis(50);
    let public = ssrf::resolve_and_validate_within(
        &no_permits,
        "93.184.216.34",
        443,
        &SsrfPolicy::deny_all(),
        deadline,
    )
    .await;
    assert_eq!(public.unwrap(), "93.184.216.34:443".parse().unwrap());

    let private = ssrf::resolve_and_validate_within(
        &no_permits,
        "10.1.2.3",
        443,
        &SsrfPolicy::deny_all(),
        deadline,
    )
    .await
    .unwrap_err();
    assert!(
        !private.to_string().contains("timed out"),
        "a private literal is refused by the policy, not by a timeout: {private}"
    );
}

/// RED: fails on the code it follows (the browser validator does its own
/// system lookup, so the test resolver is not consulted and a name that only
/// the test resolver knows is refused as unresolvable).
#[test]
fn the_browser_validator_looks_names_up_through_the_shared_lookup() {
    ssrf::test_lookup::register("browser-lookup.test", Duration::ZERO, public());
    let url = Url::parse("http://browser-lookup.test/").unwrap();
    ssrf::validate_browser_request(&url, &SsrfPolicy::deny_all())
        .expect("the shared lookup answered a public address");
}

/// An answer that is ready after the deadline, before the caller is polled
/// again, is refused: the timer alone would let it through, because a ready
/// future is taken before the timer is looked at. Pins the explicit check made
/// when the answer is accepted.
#[tokio::test]
async fn an_answer_ready_after_the_deadline_is_refused() {
    let gate = ssrf::test_lookup::register_gated("past-deadline.test", public());
    let pool = Arc::new(tokio::sync::Semaphore::new(1));
    let mut lookup = Box::pin(ssrf::lookup_within(
        &pool,
        "past-deadline.test".to_owned(),
        80,
        Duration::from_millis(50),
    ));

    // The first poll takes the permit and starts the lookup, which waits.
    assert!(futures::poll!(lookup.as_mut()).is_pending());
    // The deadline passes while the caller is not being polled, then the answer
    // arrives.
    std::thread::sleep(Duration::from_millis(100));
    gate.release();
    // The worker sends its answer, then returns its permit: waiting for the
    // permit (bounded) means the answer is already waiting for the caller.
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while pool.available_permits() == 0 && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(pool.available_permits(), 1, "the worker never finished");

    let error = lookup.await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
}
