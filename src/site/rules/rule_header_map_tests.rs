// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11415 PROXY.24: one header list for every rule read. The plain read,
//! the credentialed request, and the redirect continuation all take their
//! headers from `rule_headers`, so for the same rule they carry the same
//! headers and an unsendable one fails the same way, whichever path sends.

use super::rule_reader_checked_tests::plain_rule_with;
use super::{Credentials, ResolvedAuth};

const URL: &str = "http://127.0.0.1:8080/start";
const PAGE: &str = "http://127.0.0.1:8080/page";
const HEADERS: &str = r#"headers = { "User-Agent" = "agent-1", "X-Api-Key" = "key-1" }"#;

fn http() -> reqwest::Client {
    crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .build()
        .expect("a client")
}

/// The request a path builds carries exactly the map `rule_headers` makes, for
/// each credential choice. The credential header is in the map only when the
/// choice sends it, and is sensitive there, so the equality is not vacuous.
#[test]
fn a_request_and_a_header_map_carry_the_same_headers() {
    let rule = plain_rule_with(8080, "", HEADERS);
    let accept = Some("application/json");
    for credentials in [Credentials::Send, Credentials::Withhold] {
        let map = rule
            .rule_headers(URL, PAGE, accept, Some("sid=1"), credentials)
            .expect("the header list");
        let request = rule
            .request_on(&http(), URL, PAGE, accept, Some("sid=1"), credentials)
            .expect("a request")
            .build()
            .expect("a built request");
        assert_eq!(request.headers(), &map);
        // Map equality does not show the flag: the cookie and, when it is
        // sent, the credential header are sensitive on the built request.
        assert!(request.headers()["cookie"].is_sensitive());
        if credentials == Credentials::Send {
            assert!(request.headers()["x-api-key"].is_sensitive());
        }
        for name in ["accept", "user-agent", "cookie"] {
            assert!(map.contains_key(name), "{name} is missing: {map:?}");
        }
    }
    let sends = rule
        .rule_headers(URL, PAGE, None, None, Credentials::Send)
        .expect("the header list");
    let withholds = rule
        .rule_headers(URL, PAGE, None, None, Credentials::Withhold)
        .expect("the header list");
    assert!(sends["x-api-key"].is_sensitive());
    assert!(!withholds.contains_key("x-api-key"));
}

/// The auth header is added after the shared header list, so its own failure
/// is tested at that call site: its own message, and the secret never echoed.
#[test]
fn an_unsendable_auth_value_is_refused_without_showing_it() {
    let rule = plain_rule_with(8080, "", HEADERS);
    let auth = ResolvedAuth {
        name: "Authorization".into(),
        value: "secret-one\nsecret-two".into(),
        github_token: false,
    };
    let error = rule
        .credentialed_request(&http(), URL, PAGE, None, None, &auth)
        .expect_err("the auth value cannot be sent");
    let text = format!("{error:#}");
    assert!(
        text.contains("the auth value is not a valid header value"),
        "{text}"
    );
    assert!(!text.contains("secret-one"), "{text}");
    assert!(!text.contains("secret-two"), "{text}");
}

/// A configured header that cannot be sent fails the same way on the header
/// map and on a built request: the same message, naming the request and the
/// header, never its value.
#[test]
fn an_unsendable_configured_header_fails_the_same_way_on_every_path() {
    let rule = plain_rule_with(
        8080,
        "",
        r#"headers = { "User-Agent" = "agent-1", "X-Bad" = "line one\nline two" }"#,
    );
    let from_map = rule
        .rule_headers(URL, PAGE, None, None, Credentials::Send)
        .expect_err("the header cannot be sent");
    let from_request = rule
        .request_on(&http(), URL, PAGE, None, None, Credentials::Send)
        .expect_err("the header cannot be sent");
    let (map_text, request_text) = (format!("{from_map:#}"), format!("{from_request:#}"));
    assert_eq!(map_text, request_text);
    assert!(map_text.contains("request failed for"), "{map_text}");
    assert!(map_text.contains("X-Bad"), "{map_text}");
    assert!(!map_text.contains("line one"), "{map_text}");
    // Withheld, the same rule has nothing unsendable to send.
    assert!(
        rule.rule_headers(URL, PAGE, None, None, Credentials::Withhold)
            .is_ok()
    );
}
