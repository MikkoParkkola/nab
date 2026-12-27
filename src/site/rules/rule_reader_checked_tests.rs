// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11415 D (PROXY.11): a rule read with no credential goes through the
//! checked request path. Its first URL is approved before anything is sent, a
//! client nab did not build is refused, and a redirect to another origin
//! carries the client's own headers and not the rule's.

use super::*;
use crate::http_client::{Redirects, Route};
use crate::ssrf::SsrfPolicy;
use crate::test_loopback::{Heads, http_reply, serve_reply, serve_with};

pub(super) fn json_reply() -> Vec<u8> {
    http_reply(
        "200 OK",
        "Content-Type: application/json\r\n",
        br#"{"title":"T"}"#,
    )
}

pub(super) fn heads(seen: &Heads) -> Vec<String> {
    seen.lock()
        .expect("the log")
        .iter()
        .map(|head| head.to_ascii_lowercase())
        .collect()
}

/// A rule that reads `/start` of a local server with no credential: only the
/// harmless headers (the agent name and GitHub's version pin) are configured.
pub(super) fn plain_rule(port: u16, client_line: &str) -> ApiRuleProvider {
    let headers = "headers = { \"User-Agent\" = \"nab-rule-agent\", \"X-GitHub-Api-Version\" = \"2022-11-28\" }";
    plain_rule_with(port, client_line, headers)
}

/// [`plain_rule`] with its own `headers = ...` line (empty for none).
pub(super) fn plain_rule_with(port: u16, client_line: &str, headers_line: &str) -> ApiRuleProvider {
    let lines = [
        "[site]".to_owned(),
        "name = \"plain-reader\"".to_owned(),
        "patterns = [\"^http://127\\\\.0\\\\.0\\\\.1\"]".to_owned(),
        "[rewrite]".to_owned(),
        "from = \".*\"".to_owned(),
        format!("to = \"http://127.0.0.1:{port}/start\""),
        "[request]".to_owned(),
        client_line.to_owned(),
        headers_line.to_owned(),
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
    if crate::http_client::environment_proxies_loopback() {
        return;
    }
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

/// A cookie the client's jar already holds for the page goes with a plain rule
/// read, as it did on the client's own plain client.
#[tokio::test]
async fn a_cookie_the_client_holds_reaches_a_plain_rule_read() {
    let (port, seen) = serve_reply(json_reply());
    let client = AcceleratedClient::new()
        .expect("a client")
        .admitting_fixture_hops();
    let page = url::Url::parse(&format!("http://127.0.0.1:{port}/start")).expect("a URL");
    assert!(
        client.add_cookies("sid=held-4711", &page),
        "no cookie store"
    );
    plain_rule(port, "")
        .extract_with(page.as_str(), &client, None, None, None, |_| true)
        .await
        .expect("the read succeeds");
    let sent = heads(&seen);
    assert!(sent[0].contains("sid=held-4711"), "{sent:?}");
}

/// An error status is an error that keeps the status; a terminal 3xx answer
/// is still read, as the rule reader always did.
#[tokio::test]
async fn a_rule_read_keeps_its_status_contract() {
    let client = AcceleratedClient::new()
        .expect("a client")
        .admitting_fixture_hops();
    let (port, _) = serve_reply(http_reply("404 Not Found", "", b"gone"));
    let error = plain_rule(port, "")
        .extract_with(
            &format!("http://127.0.0.1:{port}/page"),
            &client,
            None,
            None,
            None,
            |_| true,
        )
        .await
        .expect_err("a 404 is an error");
    assert!(format!("{error:#}").contains("404"), "{error:#}");
    let body = br#"{"title":"Choice"}"#;
    let (port, _) = serve_reply(http_reply("300 Multiple Choices", "", body));
    let content = plain_rule(port, "")
        .extract_with(
            &format!("http://127.0.0.1:{port}/page"),
            &client,
            None,
            None,
            None,
            |_| true,
        )
        .await
        .expect("a terminal 3xx body is read");
    assert!(content.markdown.contains("Choice"), "{}", content.markdown);
}

/// A body cut at the size cap is an error, not fields parsed from a part.
#[tokio::test]
async fn a_rule_read_refuses_a_body_cut_at_the_cap() {
    let client = AcceleratedClient::new()
        .expect("a client")
        .admitting_fixture_hops();
    let body = vec![b'a'; crate::ssrf::DEFAULT_MAX_BODY_SIZE + 4096];
    let (port, _) = serve_reply(http_reply(
        "200 OK",
        "Content-Type: application/json\r\n",
        &body,
    ));
    let error = plain_rule(port, "")
        .extract_with(
            &format!("http://127.0.0.1:{port}/page"),
            &client,
            None,
            None,
            None,
            |_| true,
        )
        .await
        .expect_err("a cut body is not a result");
    let typed = error.chain().any(|cause| {
        cause
            .downcast_ref::<crate::http_client::BodyTooLarge>()
            .is_some()
    });
    assert!(
        typed,
        "not the typed cap refusal: {} bytes",
        format!("{error:#}").len()
    );
}

/// `client = "standard"` sends on the negotiating client, which has none of
/// the browser client's default headers: with no User-Agent configured the
/// request carries none, while the default client sends its own.
#[tokio::test]
async fn a_standard_rule_read_is_sent_on_the_negotiating_client() {
    let client = AcceleratedClient::new()
        .expect("a client")
        .admitting_fixture_hops();
    let mut agents = Vec::new();
    for client_line in ["", "client = \"standard\""] {
        let (port, seen) = serve_reply(json_reply());
        plain_rule_with(port, client_line, "")
            .extract_with(
                &format!("http://127.0.0.1:{port}/page"),
                &client,
                None,
                None,
                None,
                |_| true,
            )
            .await
            .expect("the read succeeds");
        let sent = heads(&seen);
        agents.push(sent[0].contains("user-agent:"));
    }
    assert_eq!(
        agents,
        [true, false],
        "default sends the browser agent, standard none"
    );
}

/// A loopback server that redirects `/start` and each of `/r1`..`/r{hops-1}`
/// to the next step (`hops` redirects in all) and answers the JSON document at
/// the last step.
fn serve_chain(hops: u32) -> (u16, Heads) {
    serve_with(move |head| {
        let step = head
            .split(' ')
            .nth(1)
            .and_then(|path| path.strip_prefix("/r"))
            .and_then(|n| n.parse::<u32>().ok())
            .unwrap_or(0);
        if step < hops {
            http_reply("302 Found", &format!("Location: /r{}\r\n", step + 1), b"")
        } else {
            json_reply()
        }
    })
}

/// A rule read follows as many redirects as the checked loop allows (five) and
/// refuses the next one; a client built to follow none follows none. The
/// `standard` client has the same budget.
#[tokio::test]
async fn a_rule_read_follows_five_redirects_and_refuses_a_sixth() {
    if crate::http_client::environment_proxies_loopback() {
        return;
    }
    let limit = crate::ssrf::DEFAULT_MAX_REDIRECTS;
    for client_line in ["", "client = \"standard\""] {
        let client = AcceleratedClient::new()
            .expect("a client")
            .admitting_fixture_hops();
        let (port, seen) = serve_chain(limit);
        plain_rule(port, client_line)
            .extract_with(
                &format!("http://127.0.0.1:{port}/page"),
                &client,
                None,
                None,
                None,
                |_| true,
            )
            .await
            .expect("the limit itself is followed");
        assert_eq!(heads(&seen).len(), limit as usize + 1, "{client_line:?}");
        let (port, _) = serve_chain(limit + 1);
        let error = plain_rule(port, client_line)
            .extract_with(
                &format!("http://127.0.0.1:{port}/page"),
                &client,
                None,
                None,
                None,
                |_| true,
            )
            .await
            .expect_err("one more is refused");
        let text = format!("{error:#}");
        assert!(text.contains("many redirects"), "{client_line:?}: {text}");
    }
    let none = AcceleratedClient::new_no_redirect()
        .expect("a client")
        .admitting_fixture_hops();
    let (port, seen) = serve_chain(1);
    let _ = plain_rule(port, "")
        .extract_with(
            &format!("http://127.0.0.1:{port}/page"),
            &none,
            None,
            None,
            None,
            |_| true,
        )
        .await;
    assert_eq!(heads(&seen).len(), 1, "a no-follow client followed");
}

/// On a client made by `from_clients` the hop client is the caller's, so a
/// redirect to another origin is not sent: the redirect answer is the answer.
#[tokio::test]
async fn a_rule_read_on_a_from_clients_client_stops_at_a_cross_origin_redirect() {
    if crate::http_client::environment_proxies_loopback() {
        return;
    }
    let (target_port, target_seen) = serve_reply(json_reply());
    let location = format!("Location: http://127.0.0.1:{target_port}/final\r\n");
    let (origin_port, origin_seen) = serve_reply(http_reply("302 Found", &location, b""));
    let supplied = || {
        crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("a client")
    };
    let client = AcceleratedClient::from_clients(supplied(), supplied())
        .expect("a client")
        .admitting_fixture_hops();
    let _ = plain_rule(origin_port, "")
        .extract_with(
            &format!("http://127.0.0.1:{origin_port}/page"),
            &client,
            None,
            None,
            None,
            |_| true,
        )
        .await;
    assert_eq!(heads(&origin_seen).len(), 1, "{:?}", heads(&origin_seen));
    assert!(
        heads(&target_seen).is_empty(),
        "the other origin was reached: {:?}",
        heads(&target_seen)
    );
}
