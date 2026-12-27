// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11411: a rule's configured credential header (and a resolved auth
//! value) is never re-sent after a redirect. One matrix runs the same cases
//! against the primary request, a JSON fallback, an additional fetch and a
//! concurrent fetch; local servers record every request head.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::*;
use crate::site::rules::config::SiteRuleConfig;

pub(super) const KEY: &str = "k-sentinel-11411";
/// A harmless configured header's value: it must survive every follow-up.
const VERSION: &str = "2022-11-28";
/// The value of the cookie `/start` sets on its redirect answer.
pub(super) const JAR: &str = "jar-sentinel-11411";
const STATUSES: [u16; 5] = [301, 302, 303, 307, 308];

/// What a fixture server has seen. Dropping it stops the server's thread.
pub(super) struct Heads {
    log: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    port: u16,
}

impl Drop for Heads {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the accept loop so it sees the flag.
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
    }
}

/// A local server. `/start` answers `status` with `Location: target` and sets
/// the cookie `jar`;
/// `/empty` answers an empty JSON object; `/boom` answers 500; every other
/// path answers `{"title":"done","items":[{"title":"x"}]}`. Each request head
/// is recorded; `/step` answers 302 to `/hop` on the same server, and `/hop`
/// answers 302 to the link-local metadata address. The
/// thread ends when the returned [`Heads`] is dropped.
pub(super) fn serve(status: u16, target: String) -> (u16, Heads) {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let (record, halt) = (Arc::clone(&log), Arc::clone(&stop));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            if halt.load(Ordering::SeqCst) {
                return;
            }
            let mut raw = Vec::new();
            let mut chunk = [0u8; 512];
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => raw.extend_from_slice(&chunk[..n]),
                }
            }
            let head = String::from_utf8_lossy(&raw).into_owned();
            let redirect = head.starts_with("GET /start ");
            let hop = head.starts_with("GET /hop ");
            let is_step = head.starts_with("GET /step ");
            let boom = head.starts_with("GET /boom");
            let body = if head.starts_with("GET /empty ") {
                "{}"
            } else {
                r#"{"title":"done","items":[{"title":"x"}]}"#
            };
            record.lock().unwrap().push(head);
            let reply = if is_step {
                // A first hop that stays on this server.
                "HTTP/1.1 302 Moved\r\nLocation: /hop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            } else if hop {
                // A second hop, to an address no policy admits.
                "HTTP/1.1 302 Moved\r\nLocation: http://169.254.169.254/hop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            } else if redirect {
                format!(
                    "HTTP/1.1 {status} Moved\r\nLocation: {target}\r\nSet-Cookie: jar={JAR}; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            } else if boom {
                "HTTP/1.1 500 Boom\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            } else {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    (port, Heads { log, stop, port })
}

pub(super) fn heads(seen: &Heads) -> Vec<String> {
    seen.log.lock().unwrap().clone()
}

/// Which request the matrix redirects.
#[derive(Clone, Copy, Debug)]
pub(super) enum Kind {
    Primary,
    JsonFallback,
    HtmlFallback,
    Additional,
    Concurrent,
}

/// How the credential reaches the rule.
#[derive(Clone, Copy, Debug)]
pub(super) enum Source {
    /// `headers = { "X-Api-Key" = ... }` in the rule file.
    Literal,
    /// A resolved auth value (injected: no process environment).
    Auth,
}

/// A rule whose request for `kind` is the one that gets redirected.
pub(super) fn rule(kind: Kind, source: Source) -> ApiRuleProvider {
    rule_with(kind, source, "")
}

/// [`rule`] with more lines for the rule's `[request]` table.
pub(super) fn rule_with(kind: Kind, source: Source, request_extra: &str) -> ApiRuleProvider {
    let headers = match source {
        Source::Literal => format!(
            "headers = {{ \"X-Api-Key\" = \"{KEY}\", \"X-GitHub-Api-Version\" = \"{VERSION}\" }}"
        ),
        Source::Auth => String::new(),
    };
    let from = r"^(http://127\\.0\\.0\\.1:[0-9]+)/.*";
    let (primary, extra) = match kind {
        Kind::Primary => ("start", String::new()),
        Kind::JsonFallback => (
            "empty",
            format!(
                "[[fallback]]\nrewrite_from = \"{from}\"\nrewrite_to = \"$1/start\"\ntype = \"json\"\n[fallback.json]\ntitle = \".title\"\n"
            ),
        ),
        Kind::HtmlFallback => (
            "empty",
            format!(
                "[[fallback]]\nrewrite_from = \"{from}\"\nrewrite_to = \"$1/start\"\ntype = \"html\"\n[fallback.css]\ntitle = \"h1\"\n"
            ),
        ),
        Kind::Additional => (
            "ok",
            format!(
                "[[fetch_additional]]\nprefix = \"x\"\nrewrite_from = \"{from}\"\nrewrite_to = \"$1/start\"\naccept = \"application/json\"\n[fetch_additional.json]\nt = \".title\"\n"
            ),
        ),
        Kind::Concurrent => (
            "ok",
            format!(
                "[[fetch_concurrent]]\nprefix = \"p\"\nrewrite_from = \"{from}\"\nrewrite_to = \"$1/start\"\nitems_path = \".items\"\nmax_items = 1\naccept = \"application/json\"\n[fetch_concurrent.json]\na = \".title\"\n"
            ),
        ),
    };
    let toml = format!(
        "[site]\nname = \"matrix\"\npatterns = [\"^http://127\\\\.0\\\\.0\\\\.1\"]\n\n[rewrite]\nfrom = \"{from}\"\nto = \"$1/{primary}\"\n\n[request]\naccept = \"application/json\"\n{request_extra}\n{headers}\n\n[json]\ntitle = \".title\"\n\n[template]\nformat = \"{{title}}\"\n\n{extra}"
    );
    let cfg = SiteRuleConfig::from_toml(&toml).expect("a valid matrix rule");
    ApiRuleProvider::new(cfg).expect("a valid matrix provider")
}

pub(super) fn matrix_auth(source: Source) -> Option<ResolvedAuth> {
    match source {
        Source::Literal => None,
        Source::Auth => Some(ResolvedAuth {
            name: "X-Api-Key".to_string(),
            value: KEY.to_string(),
            github_token: false,
        }),
    }
}

/// One cell of the matrix: the redirected request carries the credential, and
/// no request for the redirect target (same server or another one) does.
async fn run(kind: Kind, source: Source, status: u16, cross_origin: bool) {
    let (other_port, other_seen) = serve(200, String::new());
    let target = if cross_origin {
        format!("http://127.0.0.1:{other_port}/final")
    } else {
        "/final".to_string()
    };
    let (port, seen) = serve(status, target);
    let first = match kind {
        Kind::Primary => "start",
        Kind::JsonFallback | Kind::HtmlFallback => "empty",
        Kind::Additional | Kind::Concurrent => "ok",
    };
    let url = format!("http://127.0.0.1:{port}/{first}");
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let _ = rule(kind, source)
        .extract_with(&url, &client, None, None, matrix_auth(source), |_| true)
        .await;
    let here = heads(&seen);
    let there = heads(&other_seen);
    let ctx = format!("{kind:?} {source:?} {status} cross={cross_origin}: {here:?} / {there:?}");
    assert!(
        here.iter()
            .any(|h| h.starts_with("GET /start ") && h.contains(KEY)),
        "the redirected request lacked the credential: {ctx}"
    );
    // The redirecting URL is asked for once: a replay of it without the
    // credential would also keep the credential off the target.
    let starts = here.iter().filter(|h| h.starts_with("GET /start ")).count();
    assert_eq!(starts, 1, "the starting URL was requested again: {ctx}");
    let followed: Vec<&String> = here
        .iter()
        .chain(there.iter())
        .filter(|h| h.starts_with("GET /final "))
        .collect();
    assert!(!followed.is_empty(), "the redirect was not followed: {ctx}");
    assert!(
        followed.iter().all(|h| !h.contains(KEY)),
        "the credential followed the redirect: {ctx}"
    );
    // A harmless configured header (an API version pin) goes on to any host.
    if matches!(source, Source::Literal) {
        assert!(
            followed.iter().all(|h| h.contains(VERSION)),
            "the harmless header was dropped: {ctx}"
        );
    }
}

async fn run_all(kind: Kind, source: Source) {
    for status in STATUSES {
        for cross_origin in [false, true] {
            run(kind, source, status, cross_origin).await;
        }
    }
}

#[tokio::test]
async fn a_configured_header_is_not_resent_after_a_redirect_on_the_primary_request() {
    run_all(Kind::Primary, Source::Literal).await;
}

#[tokio::test]
async fn a_resolved_auth_value_is_not_resent_after_a_redirect() {
    run_all(Kind::Primary, Source::Auth).await;
}

#[tokio::test]
async fn a_configured_header_is_not_resent_after_a_redirect_on_a_json_fallback() {
    run_all(Kind::JsonFallback, Source::Literal).await;
}

#[tokio::test]
async fn a_configured_header_is_not_resent_after_a_redirect_on_an_html_fallback() {
    run_all(Kind::HtmlFallback, Source::Literal).await;
}

#[tokio::test]
async fn a_configured_header_is_not_resent_after_a_redirect_on_an_additional_fetch() {
    run_all(Kind::Additional, Source::Literal).await;
}

#[tokio::test]
async fn a_configured_header_is_not_resent_after_a_redirect_on_a_concurrent_fetch() {
    run_all(Kind::Concurrent, Source::Literal).await;
}

#[tokio::test]
async fn a_client_nab_did_not_build_is_refused_before_a_credential_is_sent() {
    let (port, seen) = serve(302, "/final".to_string());
    let callers = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .build()
        .unwrap();
    let client = AcceleratedClient::from_client(callers).unwrap();
    let url = format!("http://127.0.0.1:{port}/start");
    let err = rule(Kind::Primary, Source::Literal)
        .extract_with(&url, &client, None, None, None, |_| true)
        .await
        .expect_err("a credential cannot be kept off redirects on this client");
    let text = format!("{err:#}");
    assert!(text.contains("matrix"), "the rule is not named: {text}");
    assert!(
        !text.contains(KEY),
        "the credential is in the error: {text}"
    );
    let sent = heads(&seen);
    assert!(sent.is_empty(), "a request was sent: {sent:?}");
}

#[tokio::test]
async fn a_standard_client_rule_keeps_its_header_off_the_redirect_too() {
    let (port, seen) = serve(302, "/final".to_string());
    let url = format!("http://127.0.0.1:{port}/start");
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let _ = rule_with(Kind::Primary, Source::Literal, "client = \"standard\"")
        .extract_with(&url, &client, None, None, None, |_| true)
        .await;
    let sent = heads(&seen);
    let start = sent.iter().find(|h| h.starts_with("GET /start "));
    assert!(start.is_some_and(|h| h.contains(KEY)), "{sent:?}");
    let follow = sent.iter().find(|h| h.starts_with("GET /final "));
    assert!(follow.is_some_and(|h| !h.contains(KEY)), "{sent:?}");
}

/// Guards for the cookie rows of the design (the HTTP client drops an explicit
/// Cookie on a host, port or scheme change: reqwest redirect.rs): a same-origin
/// redirect keeps it, another origin gets none. The scheme change cannot be
/// shown without TLS here; the library source is the proof for it.
#[tokio::test]
async fn an_explicit_cookie_follows_a_same_origin_redirect_and_stops_at_another_origin() {
    let cookie = "sid=cookie-sentinel-11411";
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let (port, seen) = serve(302, "/final".to_string());
    let url = format!("http://127.0.0.1:{port}/start");
    let _ = rule(Kind::Primary, Source::Auth)
        .extract_with(&url, &client, Some(cookie), None, None, |_| true)
        .await;
    let sent = heads(&seen);
    assert!(
        sent.len() >= 2 && sent.iter().all(|h| h.contains(cookie)),
        "{sent:?}"
    );

    let (other_port, other_seen) = serve(200, String::new());
    let target = format!("http://127.0.0.1:{other_port}/final");
    let (port, seen) = serve(302, target);
    let url = format!("http://127.0.0.1:{port}/start");
    let _ = rule(Kind::Primary, Source::Auth)
        .extract_with(&url, &client, Some(cookie), None, None, |_| true)
        .await;
    let first = heads(&seen);
    assert!(first.iter().all(|h| h.contains(cookie)), "{first:?}");
    let other = heads(&other_seen);
    assert!(!other.is_empty(), "the redirect was not followed");
    assert!(other.iter().all(|h| !h.contains(cookie)), "{other:?}");
}

/// With a credential header and a cookie together: the cookie is carried into
/// the follow-up only on the same origin; the credential never.
#[tokio::test]
async fn a_cookie_beside_a_credential_follows_only_on_the_same_origin() {
    let cookie = "sid=cookie-sentinel-11411";
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let (port, seen) = serve(302, "/final".to_string());
    let url = format!("http://127.0.0.1:{port}/start");
    let _ = rule(Kind::Primary, Source::Literal)
        .extract_with(&url, &client, Some(cookie), None, None, |_| true)
        .await;
    let sent = heads(&seen);
    let follow = sent.iter().find(|h| h.starts_with("GET /final "));
    assert!(
        follow.is_some_and(|h| h.contains(cookie) && !h.contains(KEY)),
        "{sent:?}"
    );

    let (other_port, other_seen) = serve(200, String::new());
    // Bound, not `_`: dropping the fixture stops its server.
    let (port, _first) = serve(302, format!("http://127.0.0.1:{other_port}/final"));
    let url = format!("http://127.0.0.1:{port}/start");
    let _ = rule(Kind::Primary, Source::Literal)
        .extract_with(&url, &client, Some(cookie), None, None, |_| true)
        .await;
    let other = heads(&other_seen);
    assert!(!other.is_empty(), "the redirect was not followed");
    assert!(
        other
            .iter()
            .all(|h| !h.contains(cookie) && !h.contains(KEY)),
        "{other:?}"
    );
}
