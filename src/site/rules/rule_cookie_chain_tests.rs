// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! MIK-11415 PROXY.22: the cookies of a rule read's redirect chain.
//!
//! The rule readers used to send on the client's own cookie-keeping client, so
//! a `Set-Cookie` of every redirect hop reached the later hops and stayed in
//! the client's jar for the next read. The checked request path has to do the
//! same, under the ordinary domain and path rules.

use super::rule_reader_checked_tests::{heads, json_reply, plain_rule};
use crate::http_client::AcceleratedClient;
use crate::test_loopback::{Heads, http_reply, serve_reply, serve_with};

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

/// A cookie of one host is neither sent to a hop on another host nor kept for
/// it: hop 1 is the numeric address and sets the cookie, hop 2 is `localhost`.
#[tokio::test]
async fn a_cookie_of_one_host_does_not_reach_another_host() {
    if proxied() {
        return;
    }
    let (other_port, other_seen) = serve_reply(json_reply());
    let (port, _) = cookie_setting_redirect(format!("http://localhost:{other_port}/final"));
    let (client, rule) = (client(), plain_rule(port, ""));
    read(&rule, &client, port).await;
    read(&rule, &client, port).await;
    let landed = heads(&other_seen);
    assert_eq!(landed.len(), 2, "{landed:?}");
    assert!(
        landed.iter().all(|head| !head.contains("hop=1")),
        "the cookie crossed to another host: {landed:?}"
    );
}
