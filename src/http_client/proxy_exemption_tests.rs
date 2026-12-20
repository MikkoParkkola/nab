//! MIK-11415 PROXY.13: the resolver a hop client carries exempts exactly the
//! proxy that carries THAT hop, and nothing else. Pinned with three tests that
//! would fail if a second source of "the proxy for this hop" crept in.

use std::sync::Arc;

use hyper_util::client::proxy::matcher::Matcher;

use super::proxy_route_tests::socks5h_recorder;
use super::*;
use crate::test_loopback::{http_reply, serve_reply};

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
/// guard's, listing every environment proxy) installed by the routing step.
fn routed(source: &ProxySnapshot, url: &Url, resolver: &SsrfResolver) -> reqwest::Client {
    let choice = hop_proxy(source, url);
    let hop = Hop { url, pin: None };
    let builder = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2);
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

/// A hop no proxy carries (it is on `NO_PROXY`) has an EMPTY exemption, even
/// though the guard's own list names an environment proxy with the very same
/// name: the fixture sits at `proxy.lan`, and the policy must refuse it.
#[tokio::test]
async fn a_direct_hop_exempts_no_name() {
    let (port, _) = serve_reply(http_reply("200 OK", "", b"reached"));
    let resolver = resolver_exempting(&["proxy.lan"]);
    let url = Url::parse(&format!("http://proxy.lan:{port}/")).expect("a URL");

    // Control: the guard's resolver as it is exempts that name, so it connects.
    let plain = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .dns_resolver(Arc::new(resolver.clone()))
        .build()
        .expect("a client");
    sent(&plain, &url)
        .await
        .expect("the exempt name is resolved without the policy");

    let source = snapshot("socks5h://127.0.0.1:9", "proxy.lan");
    sent(&routed(&source, &url, &resolver), &url)
        .await
        .expect_err("a direct hop must not inherit the environment proxy's exemption");
}

/// A hop routed through proxy P exempts only P's host: P (named `proxy.lan`)
/// is dialled although the policy refuses its answer, the hop's destination
/// is named to the proxy, and another configured proxy's name stays checked.
#[tokio::test]
async fn a_hop_through_a_proxy_exempts_only_that_proxy() {
    let (port, task) = socks5h_recorder(Duration::from_secs(10)).await;
    let resolver = resolver_exempting(&["other-proxy.lan"]);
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

    // Another proxy's name is not exempt on this hop's client: a fixture
    // sits at that name, and a direct hop to it is refused by the policy.
    let (other_port, _) = serve_reply(http_reply("200 OK", "", b"reached"));
    let other = Url::parse(&format!("http://other-proxy.lan:{other_port}/")).expect("a URL");
    let direct = snapshot("socks5h://127.0.0.1:9", "other-proxy.lan");
    sent(&routed(&direct, &other, &resolver), &other)
        .await
        .expect_err("another proxy's name must not be exempt here");
}

/// A named session's guard and its credential twin share ONE matcher: the
/// value the twin routes from is the very `Arc` the guard classifies with, so
/// nothing re-read later can make them disagree.
#[test]
fn a_session_guard_and_its_twin_share_one_matcher() {
    let matcher = Arc::new(Matcher::builder().all("socks5://proxy.test:1080").build());
    let mut guard = SsrfGuard::new(SsrfPolicy::deny_all(), &Route::Environment);
    guard.names = NameCheck::Environment(Arc::clone(&matcher));
    let hop = HopGuard::from_guard(&guard);
    let twin_source = hop
        .names
        .environment_matcher()
        .expect("an environment route");
    assert!(
        Arc::ptr_eq(&twin_source, &matcher),
        "the twin routes from another matcher than the guard classifies with"
    );
    // The environment may change now: the guard and twin still agree on the
    // route of every URL, because both read the one value.
    let url = Url::parse("http://dest.test/").expect("a URL");
    assert_eq!(
        hop.pins(&url),
        connection_is_pinned(&hop.names.environment_matcher(), &url)
    );
}
