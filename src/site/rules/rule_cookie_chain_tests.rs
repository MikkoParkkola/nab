// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11415 PROXY.22: the cookies of a rule read's redirect chain.
//!
//! The rule readers used to send on the client's own cookie-keeping client, so
//! a `Set-Cookie` of every redirect hop reached the later hops and stayed in
//! the client's jar for the next read. The checked request path has to do the
//! same, under the ordinary domain and path rules.

use super::Credentials;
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

/// A host-only cookie of the numeric address is sent neither to the hop on
/// `localhost` nor to a fresh read that starts on `localhost`. This is the
/// boundary alone; that the cookie is stored for its own host is the test
/// above.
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
}

/// `heads` of `seen` that asked for exactly `path`.
fn asked_for<'a>(sent: &'a [String], path: &str) -> Vec<&'a String> {
    let prefix = format!("get {path} ");
    sent.iter()
        .filter(|head| head.starts_with(&prefix))
        .collect()
}

/// A server for the path tests: `/a/set` answers the document and sets a cookie
/// scoped to `/a`, `/a/go` redirects to `/b`, and `/a/start` does both at once
/// (sets the cookie and redirects to `/b`); everything else answers the
/// document.
fn path_scoped_cookie_server() -> (u16, Heads) {
    serve_with(|head| {
        let scoped = "Set-Cookie: p=1; Path=/a\r\n";
        if head.starts_with("GET /a/set") {
            http_reply(
                "200 OK",
                &format!("Content-Type: application/json\r\n{scoped}"),
                br#"{"title":"T"}"#,
            )
        } else if head.starts_with("GET /a/go") {
            http_reply("302 Found", "Location: /b\r\n", b"")
        } else if head.starts_with("GET /a/start") {
            http_reply("302 Found", &format!("Location: /b\r\n{scoped}"), b"")
        } else {
            json_reply()
        }
    })
}

/// RED while a hop's cookie is not kept: a cookie a redirect hop set for `/a`
/// is sent to the next read of `/a/start`, which proves the jar stored it.
#[tokio::test]
async fn a_cookie_with_a_path_is_kept_for_the_next_read_of_its_path() {
    if proxied() {
        return;
    }
    let (port, seen) = path_scoped_cookie_server();
    let client = client();
    for _ in 0..2 {
        get(&client, &format!("http://127.0.0.1:{port}/a/start"))
            .await
            .expect("the chain is followed");
    }
    let sent = heads(&seen);
    let starts = asked_for(&sent, "/a/start");
    assert_eq!(starts.len(), 2, "{sent:?}");
    assert!(!starts[0].contains("p=1"), "{sent:?}");
    assert!(starts[1].contains("p=1"), "not kept for its path: {sent:?}");
}

/// The control, green on main: a cookie a read's FINAL answer set for `/a` is
/// sent to the next read of `/a/go`.
#[tokio::test]
async fn a_cookie_a_final_answer_set_reaches_its_path_on_the_next_read() {
    if proxied() {
        return;
    }
    let (port, seen) = path_scoped_cookie_server();
    let client = client();
    get(&client, &format!("http://127.0.0.1:{port}/a/set"))
        .await
        .expect("the first read");
    get(&client, &format!("http://127.0.0.1:{port}/a/go"))
        .await
        .expect("the second read");
    let sent = heads(&seen);
    let go = asked_for(&sent, "/a/go");
    assert_eq!(go.len(), 1, "{sent:?}");
    assert!(go[0].contains("p=1"), "{sent:?}");
}

/// The boundary, RED on main (a leak from PR 716's seed header): the cookie
/// above, kept for `/a`, is NOT sent to `/b` when the next read starts at
/// `/a/go` and redirects to `/b` on the same origin. The jar chooses per hop,
/// so `/b` is outside the path.
#[tokio::test]
async fn a_cookie_with_a_path_is_not_sent_outside_it_after_a_redirect() {
    if proxied() {
        return;
    }
    let (port, seen) = path_scoped_cookie_server();
    let client = client();
    get(&client, &format!("http://127.0.0.1:{port}/a/set"))
        .await
        .expect("the first read");
    get(&client, &format!("http://127.0.0.1:{port}/a/go"))
        .await
        .expect("the second read");
    let sent = heads(&seen);
    let outside = asked_for(&sent, "/b");
    assert_eq!(outside.len(), 1, "{sent:?}");
    assert!(
        !outside[0].contains("p=1"),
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
    let error = get(&client, &format!("http://127.0.0.1:{port}/start"))
        .await
        .expect_err("the redirect to a private address is refused");
    // The refusal is the SSRF policy's, not some connection failure.
    let refused = error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<crate::error::NabError>(),
            Some(crate::error::NabError::SsrfBlocked(_))
        )
    });
    assert!(refused, "not an SSRF refusal: {error:#}");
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

/// The caller's cookie in a rule read's header list is marked sensitive, like
/// the configured credential headers, so a debug rendering never shows it.
#[test]
fn the_cookie_of_a_rule_read_is_a_sensitive_header_value() {
    let rule = plain_rule(8080, "");
    let sent_to = "http://127.0.0.1:8080/start";
    let asked = "http://127.0.0.1:8080/page";
    let headers = rule
        .rule_headers(
            sent_to,
            asked,
            None,
            Some("sid=secret-9"),
            Credentials::Send,
        )
        .expect("the header list");
    let cookie = headers
        .get(reqwest::header::COOKIE)
        .expect("a cookie header");
    assert!(cookie.is_sensitive());
    assert!(!format!("{headers:?}").contains("secret-9"), "{headers:?}");
}
