//! MIK-11415 PROXY.15: where a proxy resolves names itself (`http://`,
//! `https://`, `socks5h://`) no name is looked up on this machine: the answer
//! would decide nothing and the lookup tells the local resolver which site is
//! being fetched. Where the client resolves the name (`socks5://`, a direct
//! connection) exactly one lookup is made. Each name answers with a private
//! address, so a request that does look the name up ends at the address check
//! without opening a connection; one that does not goes on to the proxy,
//! which is a closed port here.

use std::sync::atomic::Ordering;
use std::time::Duration;

use super::*;

/// A proxy address nothing listens on: a request that reaches it fails to connect.
const CLOSED_PORT: &str = "127.0.0.1:1";

fn client_on(proxy: &str) -> AcceleratedClient {
    AcceleratedClient::new_guarded(
        SsrfPolicy::deny_all(),
        Redirects::Follow,
        &Route::Proxy(proxy.to_owned()),
    )
    .unwrap()
}

fn private() -> Vec<std::net::IpAddr> {
    vec!["10.9.8.7".parse().unwrap()]
}

/// What a checked request to `host` did: how many names were looked up here,
/// and whether the address policy refused it.
async fn request(client: &AcceleratedClient, host: &str) -> (usize, bool) {
    let lookups = ssrf::test_lookup::register(host, Duration::ZERO, private());
    let result = client
        .request_safe(&format!("http://{host}/"), SafeRequestOptions::default())
        .await;
    let refused = result
        .as_ref()
        .err()
        .is_some_and(|error| format!("{error:#}").contains("are in denied ranges"));
    (lookups.load(Ordering::SeqCst), refused)
}

#[tokio::test]
async fn a_socks5h_proxy_resolves_the_name_so_nothing_is_looked_up_here() {
    let client = client_on(&format!("socks5h://{CLOSED_PORT}"));
    let (lookups, refused) = request(&client, "proxy-resolves-socks5h.test").await;
    assert_eq!(lookups, 0, "a name was looked up on this machine");
    assert!(!refused, "the proxy's name was judged on a local answer");
}

/// What stays checked behind a proxy that resolves names itself: an IP
/// literal in a private range is refused before anything is sent. Passes
/// before and after (a pin).
#[tokio::test]
async fn a_private_ip_literal_is_still_refused_behind_a_resolving_proxy() {
    for proxy in ["socks5h", "http"] {
        let client = client_on(&format!("{proxy}://{CLOSED_PORT}"));
        let error = client
            .request_safe("http://10.9.8.7/", SafeRequestOptions::default())
            .await
            .expect_err("a private literal is refused");
        assert!(
            format!("{error:#}").contains("denied range"),
            "{proxy}: refused for another reason: {error:#}"
        );
    }
}

#[tokio::test]
async fn a_socks4a_proxy_resolves_the_name_so_nothing_is_looked_up_here() {
    let client = client_on(&format!("socks4a://{CLOSED_PORT}"));
    let (lookups, refused) = request(&client, "proxy-resolves-socks4a.test").await;
    assert_eq!(lookups, 0, "a name was looked up on this machine");
    assert!(!refused, "the proxy's name was judged on a local answer");
}

#[tokio::test]
async fn an_http_proxy_resolves_the_name_so_nothing_is_looked_up_here() {
    let client = client_on(&format!("http://{CLOSED_PORT}"));
    let (lookups, refused) = request(&client, "proxy-resolves-http.test").await;
    assert_eq!(lookups, 0, "a name was looked up on this machine");
    assert!(!refused, "the proxy's name was judged on a local answer");
}

#[tokio::test]
async fn an_https_proxy_resolves_the_name_so_nothing_is_looked_up_here() {
    let client = client_on(&format!("https://{CLOSED_PORT}"));
    let (lookups, refused) = request(&client, "proxy-resolves-https.test").await;
    assert_eq!(lookups, 0, "a name was looked up on this machine");
    assert!(!refused, "the proxy's name was judged on a local answer");
}

/// Control: `socks5://` leaves the resolving to the client, so the name is
/// looked up here once and judged on that answer.
#[tokio::test]
async fn a_socks5_proxy_leaves_the_name_to_this_machine_which_looks_it_up_once() {
    let client = client_on(&format!("socks5://{CLOSED_PORT}"));
    let (lookups, refused) = request(&client, "client-resolves-socks5.test").await;
    assert_eq!(lookups, 1);
    assert!(refused, "a private answer must be refused");
}

/// Control: a direct connection looks the name up once.
#[tokio::test]
async fn a_direct_connection_looks_the_name_up_once() {
    let client =
        AcceleratedClient::new_guarded(SsrfPolicy::deny_all(), Redirects::Follow, &Route::Direct)
            .unwrap();
    let (lookups, refused) = request(&client, "client-resolves-direct.test").await;
    assert_eq!(lookups, 1);
    assert!(refused, "a private answer must be refused");
}

/// The credential path takes the same decision as the checked loop.
#[tokio::test]
async fn a_credential_request_through_a_resolving_proxy_looks_nothing_up_here() {
    for proxy in ["socks5h", "http", "https"] {
        let host = format!("credential-{proxy}.test");
        let lookups = ssrf::test_lookup::register(&host, Duration::ZERO, private());
        let client = client_on(&format!("{proxy}://{CLOSED_PORT}"));
        let url = Url::parse(&format!("http://{host}/login")).unwrap();
        let prepared = client.credential_client(&url).await;
        assert_eq!(
            lookups.load(Ordering::SeqCst),
            0,
            "{proxy}: a name was looked up on this machine"
        );
        assert!(
            prepared.is_ok(),
            "{proxy}: refused on a local answer: {prepared:?}"
        );
    }
}

/// A session client on the environment route whose proxy variable names
/// `proxy`: it carries every name except `no-proxy.test`.
fn environment_client(proxy: &str) -> AcceleratedClient {
    let mut builder = hyper_util::client::proxy::matcher::Matcher::builder();
    builder = builder.all(proxy).no("no-proxy.test");
    let mut guard = SsrfGuard::new(SsrfPolicy::deny_all(), &Route::Environment);
    guard.names = NameCheck::Environment(Arc::new(builder.build()));
    let entry = crate::session::build_transient_entry(None, None).unwrap();
    AcceleratedClient::from_session_guarded(&entry, guard, None).unwrap()
}

#[tokio::test]
async fn an_environment_http_proxy_carries_names_so_nothing_is_looked_up_here() {
    let client = environment_client(&format!("http://{CLOSED_PORT}"));
    let (lookups, refused) = request(&client, "environment-http.test").await;
    assert_eq!(lookups, 0, "a name was looked up on this machine");
    assert!(!refused, "the carried name was judged on a local answer");
    let host = "environment-http-login.test";
    let login = ssrf::test_lookup::register(host, Duration::ZERO, private());
    let url = Url::parse(&format!("http://{host}/login")).unwrap();
    let prepared = client.credential_client(&url).await;
    assert_eq!(login.load(Ordering::SeqCst), 0);
    assert!(prepared.is_ok(), "{prepared:?}");
}

/// Control: a name the environment's proxy does not carry is a direct
/// connection, looked up once and judged.
#[tokio::test]
async fn an_environment_name_no_proxy_carries_is_looked_up_once() {
    let client = environment_client(&format!("http://{CLOSED_PORT}"));
    let (lookups, refused) = request(&client, "no-proxy.test").await;
    assert_eq!(lookups, 1);
    assert!(refused, "a private answer must be refused");
}

/// Control: an environment `socks5://` proxy leaves the name to the client.
#[tokio::test]
async fn an_environment_socks5_proxy_leaves_the_name_to_this_machine() {
    let client = environment_client(&format!("socks5://{CLOSED_PORT}"));
    let (lookups, refused) = request(&client, "environment-socks5.test").await;
    assert_eq!(lookups, 1);
    assert!(refused, "a private answer must be refused");
}

#[tokio::test]
async fn a_credential_request_through_socks5_looks_the_name_up_once() {
    let host = "credential-client-resolves.test";
    let lookups = ssrf::test_lookup::register(host, Duration::ZERO, private());
    let client = client_on(&format!("socks5://{CLOSED_PORT}"));
    let url = Url::parse(&format!("http://{host}/login")).unwrap();
    let prepared = client.credential_client(&url).await;
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
    assert!(prepared.is_err(), "a private answer must be refused");
}
