// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11415 PROXY.10a and 10b: the client that negotiates the HTTP version
//! for a credential request approves the destination on ONE prepared lookup
//! (not a second, blocking one made first) and is pinned to the address that
//! lookup approved, wherever nab resolves the name.

use std::sync::atomic::Ordering;
use std::time::Duration;

use super::proxy_route_tests::socks5h_recorder;
use super::*;

/// On a socks5 route the client resolves names itself. A credential request
/// to a name there is looked up once, and the connection asks the proxy for
/// the address that lookup approved (the pin), not for one it resolved again.
#[tokio::test]
async fn a_negotiating_credential_client_looks_up_once_and_dials_the_approved_address() {
    let answer: std::net::IpAddr = "93.184.216.34".parse().expect("an address");
    let lookups = ssrf::test_lookup::register("negotiated-once.test", Duration::ZERO, vec![answer]);
    let (port, task) = socks5h_recorder(Duration::from_secs(10)).await;
    let client = AcceleratedClient::new_guarded(
        SsrfPolicy::deny_all(),
        Redirects::Follow,
        &Route::Proxy(format!("socks5://127.0.0.1:{port}")),
    )
    .expect("a guarded client");
    let url = Url::parse("http://negotiated-once.test/login").expect("a URL");
    let sender = client
        .negotiating_credential_client(&url)
        .await
        .expect("a public name is approved")
        .expect("a client");
    // The explicit route has no resolver of its own, so a stub that does not
    // pin would hand this made-up name to the system resolver: the request is
    // bounded, and only a RED head can reach it.
    tokio::time::timeout(Duration::from_secs(20), sender.get(url.as_str()).send())
        .await
        .expect("the request ended")
        .expect_err("the recorder refuses the connection");
    assert_eq!(
        task.await.expect("recorder").as_deref(),
        Some("93.184.216.34"),
        "the proxy was not asked for the approved address"
    );
    assert_eq!(
        lookups.load(Ordering::SeqCst),
        1,
        "the name was looked up more than once"
    );
}
