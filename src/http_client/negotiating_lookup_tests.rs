//! MIK-11415 PROXY.10a: the client that negotiates the HTTP version for a
//! credential request approves the destination on the one prepared lookup,
//! not on a second, blocking lookup made first.

use std::sync::atomic::Ordering;
use std::time::Duration;

use super::*;

/// On a socks5 route the client resolves names itself. A credential request
/// to a name there is looked up once (the prepared lookup the approval
/// uses), not once more by a blocking check before it.
#[tokio::test]
async fn a_negotiating_credential_client_looks_a_name_up_once() {
    let answer: std::net::IpAddr = "93.184.216.34".parse().expect("an address");
    let lookups = ssrf::test_lookup::register("negotiated-once.test", Duration::ZERO, vec![answer]);
    let client = AcceleratedClient::new_guarded(
        SsrfPolicy::deny_all(),
        Redirects::Follow,
        &Route::Proxy("socks5://127.0.0.1:1080".to_owned()),
    )
    .expect("a guarded client");
    let url = Url::parse("http://negotiated-once.test/login").expect("a URL");
    client
        .negotiating_credential_client(&url)
        .await
        .expect("a public name is approved");
    assert_eq!(
        lookups.load(Ordering::SeqCst),
        1,
        "the name was looked up more than once"
    );
}
