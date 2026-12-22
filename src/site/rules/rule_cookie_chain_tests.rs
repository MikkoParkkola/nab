// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! MIK-11415 PROXY.22: the cookies of a rule read's redirect chain.
//!
//! The rule readers used to send on the client's own cookie-keeping client, so
//! a `Set-Cookie` of every redirect hop reached the later hops and stayed in
//! the client's jar for the next read. The checked request path has to do the
//! same, under the ordinary domain and path rules.

use super::rule_reader_checked_tests::{heads, json_reply, plain_rule};
use crate::http_client::{AcceleratedClient, HopTransport};
use crate::test_loopback::{Heads, http_reply, serve_with};

fn client() -> AcceleratedClient {
    AcceleratedClient::new()
        .expect("a client")
        .admitting_fixture_hops()
}

/// A server whose `/start` redirects to `location` and sets the cookie
/// `hop=1`; every other path answers the JSON document.
fn cookie_setting_redirect(location: String) -> (u16, Heads) {
    serve_with(move |head| {
        if head.starts_with("GET /start") {
            let fields = format!("Location: {location}\r\nSet-Cookie: hop=1; Path=/\r\n");
            http_reply("302 Found", &fields, b"")
        } else {
            json_reply()
        }
    })
}

/// One read of the rule's page on `client`.
async fn read(rule: &super::ApiRuleProvider, client: &AcceleratedClient, port: u16) {
    let page = format!("http://127.0.0.1:{port}/page");
    rule.extract_with(&page, client, None, None, None, |_| true)
        .await
        .expect("the chain is followed");
}

/// Whether the environment sends loopback traffic to a proxy, which these
/// local servers cannot see.
fn proxied() -> bool {
    crate::http_client::environment_proxies_loopback()
}

/// The control: inside one chain, the cookie hop 1 sets reaches hop 2 on the
/// same host.
#[tokio::test]
async fn a_cookie_set_on_a_redirect_hop_reaches_the_next_hop() {
    if proxied() {
        return;
    }
    let (port, seen) = cookie_setting_redirect("/final".to_owned());
    read(&plain_rule(port, ""), &client(), port).await;
    let sent = heads(&seen);
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent[1].contains("hop=1"), "hop 2 got no cookie: {sent:?}");
}

/// RED while only the final answer's cookies are kept: the cookie an earlier
/// hop set stays in the client's jar, so the next read of the same host
/// carries it on its first request.
#[tokio::test]
async fn a_cookie_set_on_a_redirect_hop_is_kept_for_the_next_read() {
    if proxied() {
        return;
    }
    let (port, seen) = cookie_setting_redirect("/final".to_owned());
    let (client, rule) = (client(), plain_rule(port, ""));
    read(&rule, &client, port).await;
    read(&rule, &client, port).await;
    let sent = heads(&seen);
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert!(
        sent[2].contains("hop=1"),
        "the second read's first request lacks the cookie: {sent:?}"
    );
}

/// One server reached under two host names: `/start` (asked as the numeric
/// address) sets a host-only cookie and redirects to the same port as
/// `localhost`; every other path answers the JSON document.
fn two_names_one_port() -> (u16, Heads) {
    let port_cell = std::sync::Arc::new(std::sync::atomic::AtomicU16::new(0));
    let reader = std::sync::Arc::clone(&port_cell);
    let (port, seen) = serve_with(move |head| {
        if head.starts_with("GET /start") {
            let port = reader.load(std::sync::atomic::Ordering::SeqCst);
            let fields =
                format!("Location: http://localhost:{port}/final\r\nSet-Cookie: hop=1; Path=/\r\n");
            http_reply("302 Found", &fields, b"")
        } else {
            json_reply()
        }
    });
    port_cell.store(port, std::sync::atomic::Ordering::SeqCst);
    (port, seen)
}

/// A rule-style read of `url` on `client`, with no headers of its own.
async fn get(client: &AcceleratedClient, url: &str) -> anyhow::Result<()> {
    client
        .get_rule_checked(
            url,
            reqwest::header::HeaderMap::new(),
            HopTransport::Browser,
        )
        .await
        .map(|_| ())
}

/// A host-only cookie of the numeric address is neither sent to the hop on
/// `localhost` nor to a fresh read that starts on `localhost`, and it IS sent
/// to a fresh read that starts on the numeric address (so it was stored).
#[tokio::test]
async fn a_cookie_of_one_host_does_not_reach_another_host() {
    if proxied() {
        return;
    }
    let (port, seen) = two_names_one_port();
    let client = client();
    get(&client, &format!("http://127.0.0.1:{port}/start"))
        .await
        .expect("the chain is followed");
    get(&client, &format!("http://localhost:{port}/probe-localhost"))
        .await
        .expect("a read on localhost");
    get(&client, &format!("http://127.0.0.1:{port}/probe-numeric"))
        .await
        .expect("a read on the numeric address");
    let sent = heads(&seen);
    let head_of = |path: &str| {
        sent.iter()
            .find(|head| head.starts_with(&format!("get {path} ")))
            .unwrap_or_else(|| panic!("no request for {path}: {sent:?}"))
    };
    assert!(
        !head_of("/final").contains("hop=1"),
        "the redirected hop got it: {sent:?}"
    );
    assert!(
        !head_of("/probe-localhost").contains("hop=1"),
        "a fresh read on the other host got it: {sent:?}"
    );
    assert!(
        head_of("/probe-numeric").contains("hop=1"),
        "the cookie was not stored for its own host: {sent:?}"
    );
}

/// A cookie scoped to `/a` goes to `/a/start` and never to `/b` of the same
/// origin, in the chain and on the next read: the jar's path rule decides per
/// hop, not one header fixed for the chain. The second read's `/a/start`
/// carrying it proves the jar kept it, so the absences are not a cookie that
/// was never stored.
#[tokio::test]
async fn a_cookie_with_a_path_goes_only_where_the_path_allows() {
    if proxied() {
        return;
    }
    let (port, seen) = serve_with(|head| {
        if head.starts_with("GET /a/start") {
            let fields = "Location: /b\r\nSet-Cookie: p=1; Path=/a\r\n";
            http_reply("302 Found", fields, b"")
        } else {
            json_reply()
        }
    });
    let client = client();
    for _ in 0..2 {
        get(&client, &format!("http://127.0.0.1:{port}/a/start"))
            .await
            .expect("the chain is followed");
    }
    let sent = heads(&seen);
    let of = |path: &str| -> Vec<&String> {
        sent.iter()
            .filter(|head| head.starts_with(&format!("get {path} ")))
            .collect()
    };
    let (starts, others) = (of("/a/start"), of("/b"));
    assert_eq!((starts.len(), others.len()), (2, 2), "{sent:?}");
    assert!(!starts[0].contains("p=1"), "{sent:?}");
    assert!(
        starts[1].contains("p=1"),
        "the cookie was not kept for its path: {sent:?}"
    );
    assert!(
        others.iter().all(|head| !head.contains("p=1")),
        "sent outside its path on /b: {sent:?}"
    );
}

/// A cookie a hop set before a later hop was refused is still kept: the read
/// fails, and the next read of the same host carries the cookie.
#[tokio::test]
async fn a_cookie_set_before_a_refused_redirect_is_kept() {
    if proxied() {
        return;
    }
    let (port, seen) = serve_with(|head| {
        if head.starts_with("GET /start") {
            let fields = "Location: http://10.0.0.5/x\r\nSet-Cookie: hop=1; Path=/\r\n";
            http_reply("302 Found", fields, b"")
        } else {
            json_reply()
        }
    });
    let client = client();
    get(&client, &format!("http://127.0.0.1:{port}/start"))
        .await
        .expect_err("the redirect to a private address is refused");
    get(&client, &format!("http://127.0.0.1:{port}/probe"))
        .await
        .expect("a later read");
    let sent = heads(&seen);
    let probe = sent
        .iter()
        .find(|head| head.starts_with("get /probe "))
        .expect("the later read reached the server");
    assert!(probe.contains("hop=1"), "the cookie was lost: {sent:?}");
}
