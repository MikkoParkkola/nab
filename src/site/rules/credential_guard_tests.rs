// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11411: the request after a credentialed redirect is the client's own
//! guarded redirect path (`request_safe`), and the credentialed first send is
//! checked before it goes out. Each test names one way the earlier hand-made
//! continuation fell short of that.

use super::credential_matrix_tests::{JAR, KEY, Kind, Source, heads, rule, rule_with, serve};
use super::*;
use crate::http_client::{Redirects, Route};
use crate::ssrf::SsrfPolicy;

fn url_of(port: u16, path: &str) -> String {
    format!("http://127.0.0.1:{port}/{path}")
}

/// A named session that approves only the first server: `/start` redirects to
/// `/step` and `/step` to `/hop` on that server (loopback, so only the
/// session's own approval admits them: a generic policy refuses both), and
/// `/hop` redirects to the metadata address. The session's approval must admit
/// the later hop `/hop` and refuse the metadata address; nothing is sent to it
/// and the credential is nowhere in the error.
#[tokio::test]
async fn a_later_hop_of_the_continuation_is_approved_by_the_session_too() {
    let (port, seen) = serve(302, "/step".to_string());
    let first = url_of(port, "start");
    let entry = crate::session::build_transient_entry(None, Some(&first)).unwrap();
    let allowed = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let client = AcceleratedClient::from_test_session(&entry, allowed).unwrap();
    let err = rule(Kind::Primary, Source::Literal)
        .extract_with(&first, &client, None, None, None, |_| true)
        .await
        .expect_err("the second hop goes to a refused address");
    let text = format!("{err:#}");
    assert!(text.contains("SSRF blocked"), "{text}");
    assert!(!text.contains(KEY), "{text}");
    let sent = heads(&seen);
    let order: Vec<&str> = sent
        .iter()
        .filter_map(|h| h.split_whitespace().nth(1))
        .collect();
    assert_eq!(
        order,
        ["/start", "/step", "/hop"],
        "the session-approved later hop was not reached: {sent:?}"
    );
    assert!(
        sent.iter()
            .filter(|h| !h.starts_with("GET /start "))
            .all(|h| !h.contains(KEY)),
        "{sent:?}"
    );
}

/// A guarded client refuses loopback: a credentialed first send to it is
/// refused before anything is sent, not only its redirects.
#[tokio::test]
async fn a_credentialed_first_send_is_checked_by_the_guard_before_it_goes_out() {
    let (port, seen) = serve(200, String::new());
    let client =
        AcceleratedClient::new_guarded(SsrfPolicy::deny_all(), Redirects::Follow, &Route::Direct)
            .unwrap();
    for source in [Source::Literal, Source::Auth] {
        let auth = super::credential_matrix_tests::matrix_auth(source);
        let err = rule(Kind::Primary, source)
            .extract_with(&url_of(port, "start"), &client, None, None, auth, |_| true)
            .await
            .expect_err("a loopback destination is refused");
        let text = format!("{err:#}");
        assert!(text.contains("SSRF blocked"), "{source:?}: {text}");
    }
    let sent = heads(&seen);
    assert!(sent.is_empty(), "a request reached the server: {sent:?}");
}

/// A `standard` rule with no credential on a client built to follow no
/// redirect gets the redirect answer back, as a default rule does.
#[tokio::test]
async fn an_uncredentialed_standard_rule_does_not_follow_on_a_no_follow_client() {
    let (port, seen) = serve(302, "/final".to_string());
    let client = AcceleratedClient::new_no_redirect()
        .unwrap()
        .admitting_fixture_hops();
    let _ = rule_with(Kind::Primary, Source::Auth, "client = \"standard\"")
        .extract_with(&url_of(port, "start"), &client, None, None, None, |_| true)
        .await;
    let sent = heads(&seen);
    assert_eq!(sent.len(), 1, "the redirect was followed: {sent:?}");
}

/// A cookie the credentialed response sets goes on to the same-origin
/// continuation (the old hand-made hop sent the client's jar), and not to
/// another origin.
#[tokio::test]
async fn a_cookie_the_credentialed_response_sets_follows_only_on_the_same_origin() {
    for source in [Source::Literal, Source::Auth] {
        let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
        let (port, seen) = serve(302, "/final".to_string());
        let auth = super::credential_matrix_tests::matrix_auth(source);
        let _ = rule(Kind::Primary, source)
            .extract_with(&url_of(port, "start"), &client, None, None, auth, |_| true)
            .await;
        let sent = heads(&seen);
        let follow = sent.iter().find(|h| h.starts_with("GET /final "));
        assert!(
            follow.is_some_and(|h| h.contains(JAR)),
            "{source:?}: the continuation lost the cookie: {sent:?}"
        );

        let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
        let (other_port, other_seen) = serve(200, String::new());
        // Bound, not `_`: dropping the fixture stops its server.
        let (port, _first) = serve(302, url_of(other_port, "final"));
        let auth = super::credential_matrix_tests::matrix_auth(source);
        let _ = rule(Kind::Primary, source)
            .extract_with(&url_of(port, "start"), &client, None, None, auth, |_| true)
            .await;
        let reached = heads(&other_seen);
        assert!(
            !reached.is_empty(),
            "{source:?}: the redirect was not followed"
        );
        assert!(
            reached.iter().all(|h| !h.contains(JAR)),
            "{source:?}: the cookie crossed origins: {reached:?}"
        );
    }
}

/// A named session's continuation is carried the same way.
#[tokio::test]
async fn a_session_continuation_carries_the_cookie_the_credentialed_response_set() {
    let (port, seen) = serve(302, "/final".to_string());
    let first = url_of(port, "start");
    let entry = crate::session::build_transient_entry(None, Some(&first)).unwrap();
    let allowed = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let client = AcceleratedClient::from_test_session(&entry, allowed).unwrap();
    let _ = rule(Kind::Primary, Source::Literal)
        .extract_with(&first, &client, None, None, None, |_| true)
        .await;
    let sent = heads(&seen);
    let follow = sent.iter().find(|h| h.starts_with("GET /final "));
    assert!(
        follow.is_some_and(|h| h.contains(JAR)),
        "the continuation lost the cookie: {sent:?}"
    );
}

/// The guarded redirect path logs the origin of each hop, never its URL: the
/// query of a continuation target may hold a signature.
#[tokio::test]
async fn the_log_of_a_continuation_has_no_query_string() {
    let sink = super::tests::LogSink::default();
    let store = std::sync::Arc::clone(&sink.0);
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || sink.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let (port, _seen) = serve(302, "/boom?sig=secret-sig-11411".to_string());
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let _ = rule(Kind::Primary, Source::Literal)
        .extract_with(&url_of(port, "start"), &client, None, None, None, |_| true)
        .await;
    let logged = String::from_utf8_lossy(&store.lock().unwrap()).into_owned();
    assert!(
        logged.contains("Response received"),
        "nothing was captured: {logged}"
    );
    assert!(!logged.contains("secret-sig-11411"), "{logged}");
}

/// The status of a failed continuation stays inspectable (a 403 or 429 is a
/// named refusal) while its URL, which may hold a signature, is not in the
/// error.
#[tokio::test]
async fn a_refusal_status_on_the_continuation_is_kept_and_its_url_is_not() {
    let (port, _seen) = serve(302, "/boom?sig=secret-sig-11411".to_string());
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let err = rule(Kind::Primary, Source::Literal)
        .extract_with(&url_of(port, "start"), &client, None, None, None, |_| true)
        .await
        .expect_err("the follow-up answers 500");
    assert!(!format!("{err:?}").contains("secret-sig-11411"), "{err:?}");
    assert!(
        format!("{err:#}").contains("500"),
        "the status is gone: {err:#}"
    );
}

/// The status error of a continuation carries no URL and is still read as a
/// site's refusal (401, 403, 429) and nothing else.
#[test]
fn a_status_error_without_a_url_is_still_read_as_a_refusal() {
    for (status, refusal) in [(401, true), (403, true), (429, true), (500, false)] {
        let err = anyhow::Error::new(StatusError(status)).context("HTTP error");
        assert_eq!(refusal_status(&err).is_some(), refusal, "{status}");
    }
}

/// MIK-11450 UPB.25 (PR 584): `/start` redirects to `/final`, which answers
/// with exactly `reply` (a whole HTTP response). Returns the port.
fn serve_start_redirecting_to(reply: Vec<u8>) -> u16 {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut raw = Vec::new();
            let mut chunk = [0u8; 512];
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => raw.extend_from_slice(&chunk[..n]),
                }
            }
            if raw.starts_with(b"GET /start ") {
                let _ = stream.write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            } else if raw.starts_with(b"GET /final ") {
                let _ = stream.write_all(&reply);
            } else {
                // Any other path is a different answer, so a client that asked
                // for the wrong place cannot pass on the reply.
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
    });
    port
}

/// A continuation that is a partial answer (a 206 that does not prove it holds
/// the whole page) or a body cut at the size cap is refused with the cap note,
/// not returned as the rule's page.
#[tokio::test]
async fn a_continuation_that_answers_partially_is_refused_with_the_cap_note() {
    let cap = crate::ssrf::DEFAULT_MAX_BODY_SIZE;
    let mut cut = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        cap + 1
    )
    .into_bytes();
    cut.resize(cut.len() + cap + 1, b'x');
    for (name, reply, note) in [
        (
            "a 206",
            b"HTTP/1.1 206 Partial Content\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                .to_vec(),
            "PARTIAL",
        ),
        ("a body cut at the cap", cut, "TRUNCATED"),
    ] {
        let port = serve_start_redirecting_to(reply);
        let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
        let err = rule(Kind::Primary, Source::Literal)
            .extract_with(&url_of(port, "start"), &client, None, None, None, |_| true)
            .await
            .expect_err("an incomplete continuation is not a page");
        let text = format!("{err:#}");
        assert!(text.contains("incomplete answer"), "{name}: {text}");
        assert!(text.contains(note), "{name}: {text}");
    }
}

/// A rule that sends to `http://proxy.lan/...` (a name the client's guard
/// treats as a configured proxy's own), with a literal credential header when
/// `credentialed` is set.
fn rule_for_proxy_name(credentialed: bool) -> ApiRuleProvider {
    let headers = if credentialed {
        format!("headers = {{ \"X-Api-Key\" = \"{KEY}\" }}")
    } else {
        String::new()
    };
    let toml = format!(
        "[site]\nname = \"proxyname\"\npatterns = [\"^http://proxy\\\\.lan\"]\n\n[rewrite]\nfrom = \"^(http://proxy\\\\.lan)(/.*)\"\nto = \"$1$2\"\n\n[request]\naccept = \"application/json\"\n{headers}\n\n[json]\ntitle = \".title\"\n\n[template]\nformat = \"{{title}}\"\n"
    );
    let cfg = SiteRuleConfig::from_toml(&toml).expect("a valid rule");
    ApiRuleProvider::new(cfg).expect("a valid provider")
}

/// MIK-11415: a rule request to the name of a configured proxy is refused
/// before it is sent, on the credentialed route (a configured credential
/// header, or a resolved auth value) and on the anonymous one alike: the name
/// is exempt from the address policy at dial because it is the proxy's.
#[tokio::test]
async fn a_rule_request_to_a_proxy_name_is_refused_on_every_send_route() {
    let client = AcceleratedClient::new_guarded_exempting_for_test(&["proxy.lan"])
        .expect("a guarded client");
    for (label, credentialed, auth) in [
        ("anonymous", false, None),
        ("literal credential", true, None),
        (
            "resolved auth",
            false,
            super::credential_matrix_tests::matrix_auth(Source::Auth),
        ),
    ] {
        let err = rule_for_proxy_name(credentialed)
            .extract_with("http://proxy.lan/start", &client, None, None, auth, |_| {
                true
            })
            .await
            .expect_err("a proxy's own name is not a destination");
        let text = format!("{err:#}");
        assert!(
            text.contains("name of a configured proxy"),
            "{label}: {text}"
        );
        assert!(!text.contains(KEY), "{label}: {text}");
    }
}
