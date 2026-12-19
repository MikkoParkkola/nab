//! MIK-11469 increment 4b: the transcription answer is read under the size cap.
//! A success is JSON and must be valid UTF-8; an error answer may be plain text
//! and is shown as it came. The endpoint is configurable, so the reads are
//! driven over the loopback server.

use super::*;
use crate::test_loopback::{http_reply, serve_reply};

const CAP: usize = crate::ssrf::DEFAULT_MAX_BODY_SIZE;

async fn answer(status: &str, body: &[u8]) -> Result<String> {
    let (port, _) = serve_reply(http_reply(status, "", body));
    let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .no_proxy()
        .build()
        .expect("a client");
    let resp = client
        .get(format!("http://127.0.0.1:{port}/"))
        .send()
        .await
        .expect("the loopback answers");
    VllmTranscriber::new("http://unused", "model")
        .extract_text(resp)
        .await
}

/// A small success body is read as before.
#[tokio::test]
async fn a_small_success_body_is_read() {
    let text = answer("200 OK", br#"{"text":"hello"}"#)
        .await
        .expect("reads");
    assert_eq!(text, "hello");
}

/// A success body over the cap is refused and the error says so.
#[tokio::test]
async fn a_success_body_over_the_cap_is_refused() {
    let mut body = br#"{"text":""#.to_vec();
    body.resize(CAP + 1, b'x');
    let error = answer("200 OK", &body).await.expect_err("over the cap");
    assert!(
        error.to_string().contains("TRUNCATED"),
        "not the cap note: {error}"
    );
}

/// A byte that is not UTF-8 in a success body is an error, not a replacement
/// character in the transcript.
#[tokio::test]
async fn a_malformed_utf8_byte_in_a_success_body_is_an_error() {
    let error = answer("200 OK", b"{\"text\":\"a\xffb\"}")
        .await
        .expect_err("malformed UTF-8 is not a transcript");
    assert!(error.to_string().contains("UTF-8"), "{error}");
}

/// An error answer in plain text is shown as it came, with the status.
#[tokio::test]
async fn a_plain_text_error_answer_is_shown() {
    let error = answer("500 Internal Server Error", b"upstream is down")
        .await
        .expect_err("an error status");
    let shown = error.to_string();
    assert!(
        shown.contains("500") && shown.contains("upstream is down"),
        "{shown}"
    );
}

/// An error answer over the cap is refused too.
#[tokio::test]
async fn an_error_answer_over_the_cap_is_refused() {
    let error = answer("500 Internal Server Error", &vec![b'x'; CAP + 1])
        .await
        .expect_err("over the cap");
    assert!(
        error.to_string().contains("TRUNCATED"),
        "not the cap note: {error}"
    );
}
