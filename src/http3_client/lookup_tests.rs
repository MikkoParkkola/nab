// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11381 WAT.3: the HTTP/3 name lookup does not block the async runtime.

use std::time::Duration;

use super::*;

/// RED against the old synchronous lookup: the lookup ran on the runtime's
/// only thread, so the timer below could not fire until it had ended.
#[tokio::test]
async fn an_http3_lookup_does_not_stall_the_runtime() {
    // A private answer: the fetch ends at the check, before any QUIC dial.
    let gate =
        crate::ssrf::test_lookup::register_gated("h3-slow.test", vec!["10.9.8.7".parse().unwrap()]);
    let client = Http3Client::new(crate::fingerprint::random_profile()).unwrap();
    let fetch = client.fetch("https://h3-slow.test/");
    let meanwhile = async {
        for _ in 0..200 {
            if gate.started() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let started = gate.started();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let still_waiting = !gate.finished();
        gate.release();
        (started, still_waiting)
    };
    let (result, (started, still_waiting)) = tokio::join!(fetch, meanwhile);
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
