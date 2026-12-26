// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11415 PROXY.13: the proxy that carries a hop client is one value nab
//! chose from the client's snapshot. These tests build hop clients and look
//! at what they refuse, what they route and what they dial.

use std::net::SocketAddr;
use std::sync::Arc;

use hyper_util::client::proxy::matcher::Matcher;

use super::proxy_route::{proxy_error, proxy_url};
use super::*;
use crate::test_loopback::{http_reply, serve_reply};

const ADDR: &str = "203.0.113.9:443";

fn address() -> SocketAddr {
    ADDR.parse().expect("an address")
}

fn spec_via(proxy: &str) -> TransportSpec {
    TransportSpec::new(
        HeaderMap::new(),
        TransportMode::Http2Adaptive,
        explicit_snapshot(proxy).expect("a proxy URL"),
    )
    .via_proxy(proxy)
}

fn hop_to(url: &Url, pin: Option<SocketAddr>) -> Option<Hop<'_>> {
    Some(Hop { url, pin })
}

fn env_matcher(proxy: &str, no_proxy: &str) -> Arc<Matcher> {
    Arc::new(Matcher::builder().all(proxy).no(no_proxy).build())
}

fn intercept_for(
    source: &ProxySnapshot,
    url: &str,
) -> Option<hyper_util::client::proxy::matcher::Intercept> {
    hop_proxy(source, &Url::parse(url).expect("a URL"))
}

/// An explicit proxy's own name is not a destination: the checked loop, the
/// checked read and `check_url` each refuse it, in any letter case, with a
/// trailing dot or another port, and none looks it up first. An explicit route
/// has no `NO_PROXY`; the environment's is covered where 691 tests it.
#[tokio::test]
#[allow(clippy::disallowed_methods, reason = "tests check_url itself")]
async fn an_explicit_proxys_own_name_is_refused_before_any_lookup() {
    use std::sync::atomic::Ordering::SeqCst;
    let route = Route::Proxy("socks5://Proxy.Test:1080".to_owned());
    let client = AcceleratedClient::new_guarded(SsrfPolicy::deny_all(), Redirects::Follow, &route)
        .expect("a guarded client");
    let answer = std::net::IpAddr::V4(std::net::Ipv4Addr::new(93, 184, 216, 34));
    let lookups = crate::ssrf::test_lookup::register("proxy.test", Duration::ZERO, vec![answer]);
    for named in [
        "http://proxy.test/",
        "http://PROXY.test./x",
        "https://Proxy.Test:8443/",
    ] {
        let sent = client
            .request_safe(named, SafeRequestOptions::default())
            .await
            .expect_err(named);
        let read = client
            .get_checked(named, HeaderMap::new())
            .await
            .expect_err(named);
        let checked = client.check_url(named).expect_err(named);
        for error in [sent, read, checked] {
            let text = format!("{error:#}");
            assert!(text.contains("configured proxy"), "{named}: {text}");
        }
    }
    assert_eq!(lookups.load(SeqCst), 0, "no name was looked up");
}

/// A proxy that resolves names itself (socks5h, http) is not a collision: the
/// hop builds and nab pins nothing under it.
#[test]
fn a_hop_named_like_a_name_resolving_proxy_builds() {
    for proxy in ["socks5h://proxy.test:1080", "http://proxy.test:3128"] {
        let spec = spec_via(proxy);
        let url = Url::parse("http://proxy.test/").expect("a URL");
        spec.build(
            reqwest::redirect::Policy::none(),
            None,
            hop_to(&url, Some(address())),
        )
        .unwrap_or_else(|error| panic!("{proxy}: {error}"));
    }
}

/// The proxy for a URL is exactly what the snapshot's matcher says,
/// `NO_PROXY` included, for the environment and for an explicit proxy.
#[test]
fn the_hop_proxy_follows_the_snapshot() {
    let source: ProxySnapshot = Some(env_matcher("socks5://proxy.lan:1080", "skip.test"));
    assert!(intercept_for(&source, "http://dest.test/").is_some());
    assert!(intercept_for(&source, "https://dest.test/").is_some());
    assert!(intercept_for(&source, "http://skip.test/").is_none());
    assert!(intercept_for(&None, "http://dest.test/").is_none());
    let explicit = explicit_snapshot("PROXY.TEST:3128").expect("a bare proxy");
    let chosen = intercept_for(&explicit, "http://dest.test/").expect("every URL");
    assert_eq!(
        proxy_url(&chosen).expect("a URL").as_str(),
        "http://proxy.test:3128/"
    );
}

/// The credentials of a SOCKS proxy survive the trip through the one proxy
/// URL: reqwest decodes them again, so a password with `@ : / %` and a space
/// must come out as it went in.
#[test]
fn socks_credentials_round_trip_through_the_proxy_url() {
    // The userinfo is written as its two encoded halves, the password
    // carrying `@ : / %` and a space once decoded.
    let (user, secret) = ("us%40er", "p%40s%3As%2F%25%20w");
    let source: ProxySnapshot = Some(env_matcher(
        &format!("socks5://{user}:{secret}@proxy.lan:1080"),
        "",
    ));
    let chosen = intercept_for(&source, "http://dest.test/").expect("a proxy");
    assert_eq!(chosen.raw_auth(), Some(("us@er", "p@s:s/% w")));
    let rebuilt = proxy_url(&chosen).expect("a URL");
    let again = Matcher::builder().all(rebuilt.as_str()).build();
    let uri: http::Uri = "http://dest.test/".parse().expect("a URI");
    let seen = again.intercept(&uri).expect("a proxy");
    assert_eq!(seen.raw_auth(), Some(("us@er", "p@s:s/% w")));
}

/// An environment SOCKS proxy with no port is dialled on 1080, the SOCKS
/// default of RFC 1928 and curl. (PROXY.14: before it, the HTTP connector's
/// fallback, port 80, was dialled.)
#[test]
fn a_portless_socks_proxy_is_dialled_on_1080() {
    let source: ProxySnapshot = Some(env_matcher("socks5://proxy.lan", ""));
    let chosen = intercept_for(&source, "http://dest.test/").expect("a proxy");
    assert_eq!(
        proxy_url(&chosen).expect("a URL").port_or_known_default(),
        Some(1080)
    );
}

/// A private proxy address is no obstacle to dialling the proxy itself: the
/// destination is named to it, and nothing is looked up here.
#[tokio::test]
async fn an_explicit_proxy_on_a_private_address_is_dialled() {
    let (port, task) = socks5h_recorder(Duration::from_secs(10)).await;
    let answer = std::net::IpAddr::V4(std::net::Ipv4Addr::new(93, 184, 216, 34));
    crate::ssrf::test_lookup::register("private-proxy-dest.test", Duration::ZERO, vec![answer]);
    let route = Route::Proxy(format!("socks5h://127.0.0.1:{port}"));
    let client = AcceleratedClient::new_guarded(SsrfPolicy::deny_all(), Redirects::Follow, &route)
        .expect("a guarded client");
    client
        .request_safe(
            "http://private-proxy-dest.test/",
            SafeRequestOptions::default(),
        )
        .await
        .expect_err("the recorder refuses the connection");
    assert_eq!(
        task.await.expect("recorder").as_deref(),
        Some("private-proxy-dest.test"),
        "the private proxy was not dialled"
    );
}

/// A named session's twin takes its proxy from the matcher its guard was
/// built with, and its admission refuses a hop named like that proxy.
#[tokio::test]
async fn a_session_twin_admission_refuses_its_guards_proxy_name() {
    let entry = crate::session::build_transient_entry(None, None).expect("an entry");
    let mut guard = SsrfGuard::exempting_for_test(&["proxy.test"]);
    guard.names = NameCheck::Environment(env_matcher("socks5://proxy.test:1080", ""));
    let client =
        AcceleratedClient::from_session_guarded(&entry, guard, None).expect("a session client");
    let post = client.secret_post_client().expect("a credential twin");
    let own_name = Url::parse("http://proxy.test/").expect("a URL");
    let error = post
        .admit_hop(&own_name, &PreLookup::default())
        .await
        .expect_err("the proxy's own name");
    assert!(error.to_string().contains("configured proxy"), "{error}");
}

/// A SOCKS5 listener that waits `wait` for one client, answers its greeting
/// with "no authentication", reads the connect request and returns the name
/// the client asked for (a `socks5h` client sends the name), after refusing
/// the connection. `None` when nothing came.
pub(super) async fn socks5h_recorder(
    wait: Duration,
) -> (u16, tokio::task::JoinHandle<Option<String>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("address").port();
    let task = tokio::spawn(async move {
        let (mut stream, _) = tokio::time::timeout(wait, listener.accept())
            .await
            .ok()?
            .ok()?;
        let mut greeting = [0_u8; 2];
        stream.read_exact(&mut greeting).await.ok()?;
        let mut methods = vec![0_u8; usize::from(greeting[1])];
        stream.read_exact(&mut methods).await.ok()?;
        stream.write_all(&[5, 0]).await.ok()?;
        let mut head = [0_u8; 4];
        stream.read_exact(&mut head).await.ok()?;
        let asked = if head[3] == 1 {
            // An address: a client that resolved the name itself (`socks5`).
            let mut ip = [0_u8; 4];
            stream.read_exact(&mut ip).await.ok()?;
            std::net::Ipv4Addr::from(ip).to_string()
        } else {
            let mut length = [0_u8; 1];
            stream.read_exact(&mut length).await.ok()?;
            let mut name = vec![0_u8; usize::from(length[0])];
            stream.read_exact(&mut name).await.ok()?;
            String::from_utf8(name).ok()?
        };
        let _ = stream.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await;
        Some(asked)
    });
    (port, task)
}

/// A hop client built from an environment snapshot sends what the snapshot's
/// matcher carries to that proxy, by name, and what `NO_PROXY` names it does
/// not send there.
#[tokio::test]
async fn a_hop_client_routes_by_its_snapshot() {
    let (port, task) = socks5h_recorder(Duration::from_secs(10)).await;
    let source: ProxySnapshot = Some(env_matcher(
        &format!("socks5h://127.0.0.1:{port}"),
        "skip.test",
    ));
    let spec = TransportSpec::new(HeaderMap::new(), TransportMode::Http2Adaptive, source);
    // A pin the routing step must ignore under a name-resolving proxy; it is
    // also what keeps a stub that pins from asking the system resolver.
    let (decoy_port, _) = serve_reply(http_reply("200 OK", "", b"decoy"));
    let decoy = SocketAddr::from(([127, 0, 0, 1], decoy_port));
    let carried = Url::parse("http://dest.test/").expect("a URL");
    let client = spec
        .build(
            reqwest::redirect::Policy::none(),
            None,
            hop_to(&carried, Some(decoy)),
        )
        .expect("a client");
    tokio::time::timeout(Duration::from_secs(20), client.get(carried.as_str()).send())
        .await
        .expect("the request ended")
        .expect_err("the proxy refuses");
    assert_eq!(task.await.expect("recorder").as_deref(), Some("dest.test"));

    let (port, task) = socks5h_recorder(Duration::from_secs(1)).await;
    let source: ProxySnapshot = Some(env_matcher(
        &format!("socks5h://127.0.0.1:{port}"),
        "skip.test",
    ));
    let spec = TransportSpec::new(HeaderMap::new(), TransportMode::Http2Adaptive, source);
    let (origin_port, _) = serve_reply(http_reply("200 OK", "", b"direct"));
    let skipped = Url::parse(&format!("http://skip.test:{origin_port}/")).expect("a URL");
    let origin = SocketAddr::from(([127, 0, 0, 1], origin_port));
    let client = spec
        .build(
            reqwest::redirect::Policy::none(),
            None,
            hop_to(&skipped, Some(origin)),
        )
        .expect("a client");
    let reply = tokio::time::timeout(Duration::from_secs(20), client.get(skipped.as_str()).send())
        .await
        .expect("the request ended")
        .expect("the bypassed hop reaches its own origin");
    assert_eq!(reply.text().await.expect("a body"), "direct");
    assert_eq!(
        task.await.expect("recorder"),
        None,
        "NO_PROXY went to the proxy"
    );
}

/// What a SOCKS5 client sent: the user name and password of its
/// username/password handshake, and the name it asked for.
type Handshake = (String, String, String);

/// A SOCKS5 listener that insists on the username/password method (RFC 1929),
/// reads the credentials and the connect request, refuses the connection and
/// returns what it saw. `None` when nothing came or the handshake was not
/// that method.
async fn socks5h_auth_recorder(
    wait: Duration,
) -> (u16, tokio::task::JoinHandle<Option<Handshake>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("address").port();
    let task = tokio::spawn(async move {
        let (mut stream, _) = tokio::time::timeout(wait, listener.accept())
            .await
            .ok()?
            .ok()?;
        let mut greeting = [0_u8; 2];
        stream.read_exact(&mut greeting).await.ok()?;
        let mut methods = vec![0_u8; usize::from(greeting[1])];
        stream.read_exact(&mut methods).await.ok()?;
        if !methods.contains(&2) {
            return None;
        }
        stream.write_all(&[5, 2]).await.ok()?;
        let mut version = [0_u8; 2];
        stream.read_exact(&mut version).await.ok()?;
        let mut user = vec![0_u8; usize::from(version[1])];
        stream.read_exact(&mut user).await.ok()?;
        let mut length = [0_u8; 1];
        stream.read_exact(&mut length).await.ok()?;
        let mut password = vec![0_u8; usize::from(length[0])];
        stream.read_exact(&mut password).await.ok()?;
        stream.write_all(&[1, 0]).await.ok()?;
        let mut head = [0_u8; 5];
        stream.read_exact(&mut head).await.ok()?;
        let mut name = vec![0_u8; usize::from(head[4])];
        stream.read_exact(&mut name).await.ok()?;
        let _ = stream.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await;
        Some((
            String::from_utf8(user).ok()?,
            String::from_utf8(password).ok()?,
            String::from_utf8(name).ok()?,
        ))
    });
    (port, task)
}

/// The credentials in an environment SOCKS proxy URL reach the proxy as the
/// username and password of the SOCKS handshake, decoded exactly once (a
/// password with `@`, `%` and a space).
#[tokio::test]
async fn a_hop_client_authenticates_to_its_socks_proxy() {
    let (port, task) = socks5h_auth_recorder(Duration::from_secs(10)).await;
    // The password is `p@ss% w%20` once decoded: its literal `%20` must
    // arrive as written, so a second decoding would show.
    let (user, secret) = ("us%40er", "p%40ss%25%20w%2520");
    let source: ProxySnapshot = Some(env_matcher(
        &format!("socks5h://{user}:{secret}@127.0.0.1:{port}"),
        "",
    ));
    let spec = TransportSpec::new(HeaderMap::new(), TransportMode::Http2Adaptive, source);
    // A pin the routing step ignores under this name-resolving proxy; it also
    // keeps a stub that pins from asking the system resolver.
    let (decoy_port, _) = serve_reply(http_reply("200 OK", "", b"decoy"));
    let decoy = SocketAddr::from(([127, 0, 0, 1], decoy_port));
    let carried = Url::parse("http://dest.test/").expect("a URL");
    let client = spec
        .build(
            reqwest::redirect::Policy::none(),
            None,
            hop_to(&carried, Some(decoy)),
        )
        .expect("a client");
    tokio::time::timeout(Duration::from_secs(20), client.get(carried.as_str()).send())
        .await
        .expect("the request ended")
        .expect_err("the recorder refuses the connection");
    let seen = task.await.expect("recorder").expect("a handshake");
    assert_eq!(
        seen,
        (
            "us@er".to_owned(),
            "p@ss% w%20".to_owned(),
            "dest.test".to_owned()
        )
    );
}

/// An error from building a proxy shows no URL: the raw reqwest error of a
/// refused connection holds one, and a proxy URL can carry credentials.
#[tokio::test]
async fn a_proxy_error_names_no_url() {
    let marker = "secret-path-4f2a";
    let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .no_proxy()
        .build()
        .expect("a client");
    let raw = tokio::time::timeout(
        Duration::from_secs(20),
        client.get(format!("http://127.0.0.1:1/{marker}")).send(),
    )
    .await
    .expect("the request ended")
    .expect_err("nothing listens on port 1");
    assert!(
        format!("{raw}").contains(marker),
        "the raw error holds no URL: {raw}"
    );
    let shown = proxy_error(raw).to_string();
    assert!(!shown.contains(marker), "the URL is in the error: {shown}");
}
