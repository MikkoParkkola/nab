// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11469 increment 4a: `read_json_capped` reads a JSON body under the size
//! cap, from the capped bytes, so a malformed byte is an error (never replaced
//! by U+FFFD the way a text decode would) and a body over the cap is refused.

use super::*;
use crate::test_loopback::{http_reply, serve_reply};

const CAP: usize = DEFAULT_MAX_BODY_SIZE;

/// Ask the loopback server at `port` for `path` with a plain test client.
async fn get(port: u16, path: &str) -> Response {
    let url = format!("http://127.0.0.1:{port}/{path}");
    let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .no_proxy()
        .build()
        .expect("a client");
    client.get(url).send().await.expect("the loopback answers")
}

fn is_too_large(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<BodyTooLarge>().is_some())
}

/// A small JSON body is parsed.
#[tokio::test]
async fn a_small_json_body_is_parsed() {
    let (port, _) = serve_reply(http_reply("200 OK", "", br#"{"a":[1,2,3]}"#));
    let value: serde_json::Value = read_json_capped(get(port, "").await)
        .await
        .expect("valid JSON reads");
    assert_eq!(value["a"][1], 2);
}

/// A JSON body over the cap is refused with the typed error, not parsed.
#[tokio::test]
async fn a_json_body_over_the_cap_is_refused() {
    let mut body = Vec::with_capacity(CAP + 8);
    body.push(b'"');
    body.resize(CAP + 1, b'x');
    body.push(b'"');
    let (port, _) = serve_reply(http_reply("200 OK", "", &body));
    let error = read_json_capped::<String>(get(port, "").await)
        .await
        .expect_err("a body over the cap");
    assert!(is_too_large(&error), "not the typed refusal: {error:#}");
}

/// A byte that is not UTF-8 inside a JSON string is an error: the body is
/// parsed from bytes, not from a lossy text decode that would hide it.
#[tokio::test]
async fn a_malformed_utf8_byte_is_an_error_not_a_replacement() {
    let (port, _) = serve_reply(http_reply("200 OK", "", b"[\"a\xffb\"]"));
    let error = read_json_capped::<Vec<String>>(get(port, "").await)
        .await
        .expect_err("malformed UTF-8 is not JSON");
    assert!(!is_too_large(&error), "{error:#}");
}

/// A parse error carries no request URL (it may hold a token).
#[tokio::test]
async fn a_parse_error_carries_no_url() {
    let marker = "secret-marker-5c1d";
    let (port, _) = serve_reply(http_reply("200 OK", "", b"not json"));
    let error = read_json_capped::<serde_json::Value>(get(port, marker).await)
        .await
        .expect_err("not JSON");
    for shown in [format!("{error:#}"), format!("{error:?}")] {
        assert!(!shown.contains(marker), "the URL is in the error: {shown}");
    }
}

/// The text form of a JSON answer is strict UTF-8: a malformed byte is an
/// error and is not replaced, a good body is returned as it is.
#[tokio::test]
async fn the_json_text_read_is_strict_utf8() {
    let (port, _) = serve_reply(http_reply("200 OK", "", "[\"café\"]".as_bytes()));
    let text = read_json_text_capped(get(port, "").await)
        .await
        .expect("valid UTF-8 reads");
    assert_eq!(text, "[\"café\"]");

    let (port, _) = serve_reply(http_reply("200 OK", "", b"[\"a\xffb\"]"));
    let error = read_json_text_capped(get(port, "").await)
        .await
        .expect_err("a malformed byte is an error");
    assert!(!is_too_large(&error), "{error:#}");
}

/// A strict UTF-8 JSON reader drops a leading byte-order mark, which a JSON
/// parser refuses and a text decode used to remove.
#[tokio::test]
async fn a_byte_order_mark_before_json_is_dropped() {
    let (port, _) = serve_reply(http_reply("200 OK", "", b"\xEF\xBB\xBF[1]"));
    let value: Vec<u8> = read_json_capped(get(port, "").await)
        .await
        .expect("a BOM does not stop the parse");
    assert_eq!(value, vec![1]);
    let (port, _) = serve_reply(http_reply("200 OK", "", b"\xEF\xBB\xBF[1]"));
    let text = read_json_text_capped(get(port, "").await)
        .await
        .expect("a BOM does not stop the text read");
    assert_eq!(text, "[1]");
}

/// A refused read returns no content, so its message must not say content
/// follows. It still names the cap and keeps the leading word users and tools
/// look for.
#[test]
fn a_cap_refusal_does_not_promise_content() {
    let text = BodyTooLarge { cap: 10 }.to_string();
    assert!(text.starts_with("TRUNCATED:"), "{text}");
    assert!(text.contains("10-byte cap"), "{text}");
    assert!(text.contains("none of it was kept"), "{text}");
    assert!(!text.contains("content below"), "{text}");
}

/// The strict text read is under the cap too.
#[tokio::test]
async fn the_json_text_read_is_capped() {
    let (port, _) = serve_reply(http_reply("200 OK", "", &vec![b'x'; CAP + 1]));
    let error = read_json_text_capped(get(port, "").await)
        .await
        .expect_err("a body over the cap");
    assert!(is_too_large(&error), "not the typed refusal: {error:#}");
}
