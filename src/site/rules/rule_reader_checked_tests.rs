// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! MIK-11415 D (PROXY.11): a rule read with no credential goes through the
//! checked request path. Its first URL is approved before anything is sent, a
//! client nab did not build is refused, and a redirect to another origin
//! carries the client's own headers and not the rule's.

use super::*;
use crate::http_client::{Redirects, Route};
use crate::ssrf::SsrfPolicy;
use crate::test_loopback::{Heads, http_reply, serve_reply};

fn json_reply() -> Vec<u8> {
    http_reply(
        "200 OK",
        "Content-Type: application/json\r\n",
        br#"{"title":"T"}"#,
    )
}

fn heads(seen: &Heads) -> Vec<String> {
    seen.lock()
        .expect("the log")
        .iter()
        .map(|head| head.to_ascii_lowercase())
        .collect()
}

/// A rule that reads `/start` of a local server with no credential: only the
/// harmless headers (the agent name and GitHub's version pin) are configured.
fn plain_rule(port: u16, client_line: &str) -> ApiRuleProvider {
    let lines = [
        "[site]".to_owned(),
        "name = \"plain-reader\"".to_owned(),
        "patterns = [\"^http://127\\\\.0\\\\.0\\\\.1\"]".to_owned(),
        "[rewrite]".to_owned(),
        "from = \".*\"".to_owned(),
        format!("to = \"http://127.0.0.1:{port}/start\""),
        "[request]".to_owned(),
        client_line.to_owned(),
        "headers = { \"User-Agent\" = \"nab-rule-agent\", \"X-GitHub-Api-Version\" = \"2022-11-28\" }"
            .to_owned(),
        "[json]".to_owned(),
        "title = \".title\"".to_owned(),
        "[template]".to_owned(),
        "format = \"{title}\"".to_owned(),
    ];
    let config = SiteRuleConfig::from_toml(&lines.join("\n")).expect("a valid rule");
    ApiRuleProvider::new(config).expect("a provider")
}

fn deny_all_client() -> AcceleratedClient {
    AcceleratedClient::new_guarded(SsrfPolicy::deny_all(), Redirects::Follow, &Route::Direct)
        .expect("a guarded client")
}

/// The first URL of a plain rule read is approved before it is sent: a
/// loopback address is refused by a deny-all client and nothing reaches the
/// server. (A plain request to an IP literal skips the client's resolver, so
/// only the checked path can refuse it.)
#[tokio::test]
async fn a_first_rule_read_to_a_refused_address_sends_nothing() {
    for client_line in ["", "client = \"standard\""] {
        let (port, seen) = serve_reply(json_reply());
        let page = format!("http://127.0.0.1:{port}/page");
        let error = plain_rule(port, client_line)
            .extract_with(&page, &deny_all_client(), None, None, None, |_| true)
            .await
            .expect_err("the address is refused");
        assert!(
            heads(&seen).is_empty(),
            "{client_line:?}: a request was sent: {:?} ({error:#})",
            heads(&seen)
        );
    }
}

/// A client built from the caller's own reqwest client is refused before any
/// send, naming `from_clients` (MIK-11484), as every checked read is.
#[tokio::test]
async fn a_rule_read_on_a_from_client_client_is_refused_before_any_send() {
    let (port, seen) = serve_reply(json_reply());
    let callers = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .build()
        .expect("a client");
    let client = AcceleratedClient::from_client(callers).expect("a client");
    let page = format!("http://127.0.0.1:{port}/page");
    let error = plain_rule(port, "")
        .extract_with(&page, &client, None, None, None, |_| true)
        .await
        .expect_err("the read is refused");
    assert!(format!("{error:#}").contains("from_clients"), "{error:#}");
    assert!(heads(&seen).is_empty(), "{:?}", heads(&seen));
}

/// A redirect to another origin carries the client's own User-Agent and
/// Accept, not the rule's agent name nor its other configured headers; the
/// first request carries them all.
#[tokio::test]
async fn a_cross_origin_rule_redirect_carries_the_clients_own_headers() {
    let (target_port, target_seen) = serve_reply(json_reply());
    let location = format!("Location: http://127.0.0.1:{target_port}/final\r\n");
    let (origin_port, origin_seen) = serve_reply(http_reply("302 Found", &location, b""));
    let client = AcceleratedClient::new()
        .expect("a client")
        .admitting_fixture_hops();
    let page = format!("http://127.0.0.1:{origin_port}/page");
    plain_rule(origin_port, "")
        .extract_with(&page, &client, None, None, None, |_| true)
        .await
        .expect("the redirect is followed");
    let first = heads(&origin_seen);
    assert!(
        first[0].contains("user-agent: nab-rule-agent"),
        "the origin did not get the rule's agent name: {first:?}"
    );
    assert!(first[0].contains("x-github-api-version"), "{first:?}");
    let landed = heads(&target_seen);
    assert_eq!(landed.len(), 1, "{landed:?}");
    assert!(
        landed[0].contains("user-agent:"),
        "no User-Agent: {landed:?}"
    );
    assert!(landed[0].contains("accept:"), "no Accept: {landed:?}");
    assert!(
        !landed[0].contains("nab-rule-agent"),
        "the rule's agent name left its origin: {landed:?}"
    );
    assert!(
        !landed[0].contains("x-github-api-version"),
        "a configured header left its origin: {landed:?}"
    );
}
