//! MIK-11415 PROXY.13: the resolver a hop client carries exempts exactly the
//! proxy that carries THAT hop, and nothing else. Pinned with tests that would
//! fail if a second source of "the proxy for this hop" crept in.

use std::sync::Arc;

use hyper_util::client::proxy::matcher::Matcher;

use super::proxy_route::exempt_host;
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

/// Whether the SSRF policy is what refused the request: its refusal is
/// somewhere in the error's chain of causes.
fn refused_by_policy(error: &reqwest::Error) -> bool {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = cause {
        if current.to_string().contains("denied DNS answer") {
            return true;
        }
        cause = current.source();
    }
    false
}

/// A hop no proxy carries (it is on `NO_PROXY`) has an EMPTY exemption, even
/// though the guard's own list names an environment proxy with the very same
/// name: the fixture sits at `proxy.lan`, and the policy must refuse it.
#[tokio::test]
async fn a_direct_hop_exempts_no_name() {
    let (port, _) = serve_reply(http_reply("200 OK", "", b"reached"));
    let resolver = resolver_exempting(&["proxy.lan"]);
    let url = Url::parse(&format!("http://proxy.lan:{port}/")).expect("a URL");

    // Control: the guard's resolver as it is exempts that name, so it connects
    // and the fixture answers (no environment proxy can intervene).
    let plain = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .no_proxy()
        .dns_resolver(Arc::new(resolver.clone()))
        .build()
        .expect("a client");
    let reply = sent(&plain, &url)
        .await
        .expect("the exempt name is resolved without the policy");
    assert_eq!(reply.text().await.expect("a body"), "reached");

    let source = snapshot("socks5h://127.0.0.1:9", "proxy.lan");
    let error = sent(&routed(&source, &url, &resolver), &url)
        .await
        .expect_err("a direct hop must not inherit the environment proxy's exemption");
    assert!(refused_by_policy(&error), "not a policy refusal: {error:?}");
}

/// A hop routed through proxy P exempts only P's host: P (named `proxy.lan`)
/// is dialled although the policy refuses its answer, and the hop's
/// destination is named to the proxy.
#[tokio::test]
async fn a_hop_through_a_proxy_dials_that_proxy_by_name() {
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
}

/// The one name a routed hop client exempts is the host of the proxy chosen
/// for THAT hop, however many proxies the environment names; a hop no proxy
/// carries exempts none. `route_hop` installs exactly this value.
#[test]
fn the_exemption_is_the_chosen_proxys_host_and_nothing_else() {
    let source = Some(Arc::new(
        Matcher::builder()
            .http("http://proxy-one.lan:3128")
            .https("socks5h://proxy-two.lan:1080")
            .no("skip.test")
            .build(),
    ));
    let host = |url: &str| {
        let url = Url::parse(url).expect("a URL");
        exempt_host(hop_proxy(&source, &url).as_ref()).expect("a host")
    };
    assert_eq!(host("http://a.test/").as_deref(), Some("proxy-one.lan"));
    assert_eq!(host("https://a.test/").as_deref(), Some("proxy-two.lan"));
    assert_eq!(host("http://skip.test/"), None);
    assert_eq!(host("https://skip.test/"), None);
    // The resolver a hop client carries holds that host and no other.
    let resolver = resolver_exempting(&["proxy-one.lan", "proxy-two.lan"]);
    assert_eq!(
        resolver.exempting(Some("proxy-two.lan")).exempt,
        ["proxy-two.lan"]
    );
    assert!(
        resolver.exempting(None).exempt.is_empty(),
        "a hop no proxy carries must exempt no name"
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
    let proxy = format!("socks5h://127.0.0.1:{port}");
    guard.names = NameCheck::Environment(Arc::new(Matcher::builder().all(proxy.as_str()).build()));
    let client = AcceleratedClient::from_session_guarded(&entry, HopGuard::from_guard(&guard))
        .expect("a session client");
    let post = client.secret_post_client().expect("a credential twin");
    let url = Url::parse("http://dest.test/").expect("a URL");
    let twin = post.client(&url, None).expect("a twin client");
    sent(&twin, &url)
        .await
        .expect_err("the recorder refuses the connection");
    assert_eq!(task.await.expect("recorder").as_deref(), Some("dest.test"));
}
