// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11411 edge cases of the credential redirect handling: a terminal 304,
//! a redirect loop, a host change, the SSRF check on the continuation, a
//! client that follows no redirect, the URL kept out of errors, and the
//! sensitive flag on configured values. The matrix itself is in
//! `credential_matrix_tests`.

use super::credential_matrix_tests::{KEY, Kind, Source, heads, rule, rule_with, serve};
use super::*;

const SIGNED: &str = "secret-sig-11411";
const COOKIE: &str = "sid=cookie-sentinel-11411";

fn url_of(port: u16, path: &str) -> String {
    format!("http://127.0.0.1:{port}/{path}")
}

#[tokio::test]
async fn a_304_is_the_final_answer_and_nothing_is_followed() {
    let (port, seen) = serve(304, "/final".to_string());
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let _ = rule(Kind::Primary, Source::Literal)
        .extract_with(&url_of(port, "start"), &client, None, None, None, |_| true)
        .await;
    let sent = heads(&seen);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].contains(KEY), "{sent:?}");
}

#[tokio::test]
async fn a_redirect_loop_ends_and_only_the_first_request_has_the_credential() {
    let (port, seen) = serve(302, "/start".to_string());
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let err = rule(Kind::Primary, Source::Literal)
        .extract_with(&url_of(port, "start"), &client, None, None, None, |_| true)
        .await
        .expect_err("a loop is an error");
    let sent = heads(&seen);
    assert!(sent.len() > 1 && sent.len() < 20, "{} requests", sent.len());
    assert!(sent[0].contains(KEY), "{sent:?}");
    assert!(sent[1..].iter().all(|h| !h.contains(KEY)), "{sent:?}");
    assert!(!format!("{err:#}").contains(KEY));
}

/// A redirect to another host name (127.0.0.1 to localhost): the explicit
/// cookie is not carried, with or without a credential on the request.
#[tokio::test]
async fn an_explicit_cookie_does_not_cross_a_host_change() {
    for source in [Source::Auth, Source::Literal] {
        let (other_port, other_seen) = serve(200, String::new());
        let (port, seen) = serve(302, format!("http://localhost:{other_port}/final"));
        let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
        let _ = rule(Kind::Primary, source)
            .extract_with(
                &url_of(port, "start"),
                &client,
                Some(COOKIE),
                None,
                None,
                |_| true,
            )
            .await;
        let sent = heads(&seen);
        let first = sent.iter().find(|h| h.starts_with("GET /start "));
        assert!(first.is_some_and(|h| h.contains(COOKIE)), "{sent:?}");
        let reached = heads(&other_seen);
        assert!(
            !reached.is_empty(),
            "{source:?}: the redirect was not followed"
        );
        assert!(
            reached
                .iter()
                .all(|h| !h.contains(COOKIE) && !h.contains(KEY)),
            "{source:?}: {reached:?}"
        );
    }
}

/// The destination check applies to the hand-made hop: a named session that
/// approves only the first server must refuse the redirect to another one,
/// and the other server sees no connection.
#[tokio::test]
async fn a_refused_continuation_destination_receives_no_connection() {
    let (other_port, other_seen) = serve(200, String::new());
    let target = url_of(other_port, "final");
    let (port, seen) = serve(302, target);
    let first = url_of(port, "start");
    let entry = crate::session::build_transient_entry(None, Some(&first)).unwrap();
    let allowed = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let client = AcceleratedClient::from_test_session(&entry, allowed).unwrap();
    let err = rule(Kind::Primary, Source::Literal)
        .extract_with(&first, &client, None, None, None, |_| true)
        .await
        .expect_err("the continuation destination is refused");
    let text = format!("{err:#}");
    assert!(text.contains("SSRF blocked"), "{text}");
    assert!(!text.contains(KEY), "{text}");
    assert!(!heads(&seen).is_empty(), "the first request was not sent");
    let reached = heads(&other_seen);
    assert!(
        reached.is_empty(),
        "the refused host was reached: {reached:?}"
    );
}

/// A client built to follow no redirect keeps that choice: the redirect
/// answer is returned and nothing is continued.
#[tokio::test]
async fn a_client_that_follows_no_redirect_is_not_made_to_follow_one() {
    let (port, seen) = serve(302, "/final".to_string());
    let client = AcceleratedClient::new_no_redirect().unwrap();
    let _ = rule(Kind::Primary, Source::Literal)
        .extract_with(&url_of(port, "start"), &client, None, None, None, |_| true)
        .await;
    let sent = heads(&seen);
    assert_eq!(sent.len(), 1, "the redirect was followed: {sent:?}");
}

/// A signed redirect target is not echoed into an error.
#[tokio::test]
async fn the_redirect_target_query_is_not_in_the_error() {
    let target = format!("/boom?sig={SIGNED}");
    let (port, _seen) = serve(302, target);
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let err = rule(Kind::Primary, Source::Literal)
        .extract_with(&url_of(port, "start"), &client, None, None, None, |_| true)
        .await
        .expect_err("the follow-up answers 500");
    let text = format!("{err:#}");
    assert!(text.contains("500"), "{text}");
    assert!(
        !text.contains(SIGNED),
        "the signed query is in the error: {text}"
    );
}

/// The origin test behind "carry the explicit cookie into the follow-up":
/// a change of scheme alone (same host, same explicit port) is another origin,
/// as is a change of host or of port. The HTTP client's own drop of the
/// `Cookie` header on such a change is reqwest `redirect.rs:239-252`.
#[test]
fn a_scheme_only_change_is_another_origin() {
    assert!(!same_origin(
        "https://example.test:8443/a",
        "http://example.test:8443/a"
    ));
    assert!(!same_origin(
        "http://example.test:8080/a",
        "https://example.test:8080/a"
    ));
    assert!(!same_origin("http://a.test/x", "http://b.test/x"));
    assert!(!same_origin("http://a.test:1/x", "http://a.test:2/x"));
    assert!(same_origin("http://a.test:1/x", "http://a.test:1/y?q=1"));
}

/// A configured credential value is marked sensitive, as a resolved one is.
#[test]
fn a_configured_credential_value_is_marked_sensitive() {
    let http = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .build()
        .unwrap();
    let url = "http://127.0.0.1:1/start";
    let request = rule_with(Kind::Primary, Source::Literal, "")
        .request_on(&http, url, url, None, None, Credentials::Send)
        .expect("the request is built")
        .build()
        .unwrap();
    let header = request
        .headers()
        .get("x-api-key")
        .expect("the configured header is on the request");
    assert!(
        header.is_sensitive(),
        "the configured value is not sensitive"
    );
    assert!(!format!("{:?}", request.headers()).contains(KEY));
}

/// MIK-11441 SCOPE.15: the cookie header selected for the page goes on a rule
/// request to the same registered domain, but one selected for an https page
/// never goes out over plain http (a Secure cookie would be sent in clear).
/// Another registered domain never gets it.
#[test]
fn a_cookie_selected_for_an_https_page_does_not_go_over_plain_http() {
    let http = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .build()
        .unwrap();
    let provider = rule(Kind::Primary, Source::Literal);
    let carries = |url: &str, page: &str| {
        provider
            .request_on(&http, url, page, None, Some("sid=1"), Credentials::Withhold)
            .expect("the request is built")
            .build()
            .unwrap()
            .headers()
            .contains_key("cookie")
    };
    let secure_page = "https://www.example.com/p";
    assert!(carries("https://api.example.com/x", secure_page));
    assert!(!carries("http://api.example.com/x", secure_page));
    assert!(!carries("https://api.other.com/x", secure_page));
    let plain_page = "http://www.example.com/p";
    assert!(carries("http://api.example.com/x", plain_page));
    assert!(carries("https://api.example.com/x", plain_page));
}

/// The one decision both the request and the log text use: the cookies go
/// where `request_on` would attach them, and an unreadable address gets none.
#[test]
fn the_cookie_decision_is_one_function_for_request_and_report() {
    assert!(cookie_goes(
        "https://a.example.com/",
        "https://b.example.com/"
    ));
    assert!(!cookie_goes(
        "http://a.example.com/",
        "https://b.example.com/"
    ));
    assert!(!cookie_goes(
        "https://a.other.org/",
        "https://b.example.com/"
    ));
    assert!(!cookie_goes("not a url", "https://b.example.com/"));
    assert!(!cookie_goes("https://a.example.com/", "not a url"));
}

/// A rule with no credential, sent the page's cookies, takes the same route as
/// a credentialed rule: the no-redirect client, then the guarded continuation.
/// On a redirect loop the two routes spend the same number of requests; the
/// ordinary client's own redirect policy would not (the https to http hop
/// cannot be shown on the wire: the fixture has no TLS).
#[tokio::test]
async fn the_first_cookie_bearing_rule_request_uses_the_no_redirect_client() {
    let toml = "[site]\nname = \"cookie-only\"\npatterns = [\"^http://127\\\\.0\\\\.0\\\\.1\"]\n\n\
        [rewrite]\nfrom = \".*\"\nto = \"http://127.0.0.1:PORT/start\"\n\n\
        [json]\ntitle = \".title\"\n\n[template]\nformat = \"{title}\"\n";
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let (twin_port, twin_seen) = serve(302, "/start".to_string());
    let _ = rule(Kind::Primary, Source::Literal)
        .extract_with(
            &url_of(twin_port, "start"),
            &client,
            Some(COOKIE),
            None,
            None,
            |_| true,
        )
        .await;
    let (port, seen) = serve(302, "/start".to_string());
    let cfg = SiteRuleConfig::from_toml(&toml.replace("PORT", &port.to_string())).unwrap();
    let _ = ApiRuleProvider::new(cfg)
        .unwrap()
        .extract_with(
            &url_of(port, "page"),
            &client,
            Some(COOKIE),
            None,
            None,
            |_| true,
        )
        .await;
    let (twin, plain) = (heads(&twin_seen), heads(&seen));
    assert!(plain.iter().any(|h| h.contains(COOKIE)), "{plain:?}");
    assert_eq!(plain.len(), twin.len(), "{plain:?} / {twin:?}");
}

/// The advice on a refused answer follows the request that got it: a request
/// that carried no cookie is not reported as one that did.
#[test]
fn a_refusal_reports_the_cookie_state_of_its_own_request() {
    let refused = |carried| {
        let err = mark_cookies(
            anyhow::Error::new(StatusError(403)).context("HTTP error"),
            carried,
        );
        refusal_status(&err).expect("a 403 is a refusal").cookies
    };
    assert!(refused(true));
    assert!(!refused(false));
    // An inner hop's mark is kept when an outer layer marks again.
    let inner = mark_cookies(anyhow::Error::new(StatusError(401)), false);
    assert!(!refusal_status(&mark_cookies(inner, true)).unwrap().cookies);
}

/// A tiny server: each request line is answered by the first `(prefix, reply)`
/// whose prefix it starts with.
fn answer_by_path(table: Vec<(&'static str, String)>) -> u16 {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            // Read to the end of the request head: one read may hold only
            // part of the request line.
            let mut raw = Vec::new();
            let mut chunk = [0u8; 512];
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => raw.extend_from_slice(&chunk[..n]),
                }
            }
            let head = String::from_utf8_lossy(&raw).into_owned();
            let reply = table
                .iter()
                .find(|(prefix, _)| head.starts_with(prefix))
                .map_or("HTTP/1.1 404 No\r\nContent-Length: 0\r\n\r\n", |(_, r)| {
                    r.as_str()
                });
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    port
}

/// The refusal comes from the hop that got it. Here the first redirect stays on
/// the page's origin and the second leaves it; the refusing hop carried no
/// cookie, and the advice must say so.
#[tokio::test]
async fn a_refusal_after_a_redirect_that_left_the_origin_reports_no_cookie() {
    let refused = answer_by_path(vec![(
        "GET /",
        "HTTP/1.1 403 No\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
    )]);
    let first = answer_by_path(vec![
        (
            "GET /mid ",
            format!(
                "HTTP/1.1 302 Moved\r\nLocation: http://localhost:{refused}/x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        ),
        (
            "GET /start ",
            "HTTP/1.1 302 Moved\r\nLocation: /mid\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
        ),
    ]);
    let toml = format!(
        "[site]\nname = \"cookie-only\"\npatterns = [\"^http://127\\\\.0\\\\.0\\\\.1\"]\n\n\
        [rewrite]\nfrom = \".*\"\nto = \"http://127.0.0.1:{first}/start\"\n\n\
        [json]\ntitle = \".title\"\n\n[template]\nformat = \"{{title}}\"\n"
    );
    let cfg = SiteRuleConfig::from_toml(&toml).unwrap();
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let err = ApiRuleProvider::new(cfg)
        .unwrap()
        .extract_with(
            &url_of(first, "page"),
            &client,
            Some(COOKIE),
            None,
            None,
            |_| true,
        )
        .await
        .expect_err("the last hop is refused");
    let refusal = err.downcast_ref::<crate::site::ReaderRefused>();
    let refusal = refusal.unwrap_or_else(|| panic!("not a refusal: {err:#}"));
    assert!(!refusal.cookies_sent, "{err:#}");
}
