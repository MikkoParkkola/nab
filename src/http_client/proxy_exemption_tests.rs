// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11415 PROXY.13: a hop client routes from the one snapshot of its
//! client and carries the guard's resolver as the guard holds it. Pinned with
//! tests that would fail if a second source of "the proxy for this hop" crept
//! in.

use std::sync::Arc;

use hyper_util::client::proxy::matcher::Matcher;

use super::proxy_route_tests::socks5h_recorder;
use super::*;

/// A resolver that refuses every private answer (so a loopback fixture is
/// reachable only through an exemption), answers every name with the local
/// host, and lists `exempt` as the names it resolves without the policy.
fn resolver_exempting(exempt: &[&str]) -> SsrfResolver {
    SsrfResolver {
        policy: SsrfPolicy::deny_all(),
        exempt: exempt.iter().map(|name| (*name).to_owned()).collect(),
        lookup: Some(Arc::new(|_: &str| {
            vec![SocketAddr::from(([127, 0, 0, 1], 0))]
        })),
        admit: Vec::new(),
    }
}

fn snapshot(proxy: &str, no_proxy: &str) -> ProxySnapshot {
    Some(Arc::new(Matcher::builder().all(proxy).no(no_proxy).build()))
}

/// A hop client for `url` routed from `source`, with `resolver` (the
/// guard's, listing every proxy it knows) installed by the routing step.
fn routed(source: &ProxySnapshot, url: &Url, resolver: &SsrfResolver) -> reqwest::Client {
    let choice = hop_proxy(source, url);
    let hop = Hop { url, pin: None };
    let builder = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2).no_proxy();
    route_hop(builder, choice.as_ref(), Some(&hop), Some(resolver))
        .expect("a routed builder")
        .build()
        .expect("a client")
}

/// One GET on `client` that must end: a name that cannot be resolved by the
/// resolver the client carries fails here instead of waiting.
async fn sent(client: &reqwest::Client, url: &Url) -> Result<reqwest::Response, reqwest::Error> {
    tokio::time::timeout(Duration::from_secs(20), client.get(url.as_str()).send())
        .await
        .expect("the request ended")
}

/// A hop routed through proxy P dials P by name although the policy refuses
/// P's answer (the guard's resolver lists P), and the hop's destination is
/// named to the proxy, not looked up here.
#[tokio::test]
async fn a_hop_through_a_proxy_dials_that_proxy_by_name() {
    let (port, task) = socks5h_recorder(Duration::from_secs(10)).await;
    let resolver = resolver_exempting(&["proxy.lan"]);
    let source = snapshot(&format!("socks5h://proxy.lan:{port}"), "");
    let url = Url::parse("http://dest.test/").expect("a URL");
    sent(&routed(&source, &url, &resolver), &url)
        .await
        .expect_err("the recorder refuses the connection");
    assert_eq!(
        task.await.expect("recorder").as_deref(),
        Some("dest.test"),
        "the proxy's own name was not exempt, or the hop did not go through it"
    );
}

/// A named session's credential twin routes from the matcher its guard was
/// built with: a guard whose environment names a SOCKS proxy sends a hop
/// through it, and the proxy sees the destination by name. Nothing the
/// process environment says later can matter, because the twin never reads it.
#[tokio::test]
async fn a_session_twin_routes_through_its_guards_proxy() {
    let (port, task) = socks5h_recorder(Duration::from_secs(10)).await;
    let entry = crate::session::build_transient_entry(None, None).expect("an entry");
    let mut guard = SsrfGuard::new(SsrfPolicy::deny_all(), &Route::Environment);
    let proxy_url = format!("socks5h://127.0.0.1:{port}");
    guard.names =
        NameCheck::Environment(Arc::new(Matcher::builder().all(proxy_url.as_str()).build()));
    let client =
        AcceleratedClient::from_session_guarded(&entry, guard, None).expect("a session client");
    let twin_maker = client.secret_post_client().expect("a credential twin");
    let url = Url::parse("http://dest.test/").expect("a URL");
    let twin = twin_maker.client(&url, None).expect("a twin client");
    sent(&twin, &url)
        .await
        .expect_err("the recorder refuses the connection");
    assert_eq!(task.await.expect("recorder").as_deref(), Some("dest.test"));
}
