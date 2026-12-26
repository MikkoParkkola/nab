// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11469 increment 4b: the transcription answer is read under the size cap.
//! A success is JSON and must be valid UTF-8; an error answer may be plain text
//! and is shown as it came. The endpoint is configurable, so the reads are
//! driven over the loopback server. The fixture sends a finite body and
//! closes; a failure carries only the first characters of the message, so an
//! over-long answer never becomes a multi-megabyte assertion message.

use std::time::Duration;

use super::*;
use crate::test_loopback::{http_reply, serve_reply};

const CAP: usize = crate::ssrf::DEFAULT_MAX_BODY_SIZE;

/// The text read from an answer, or the first 160 characters of the error.
async fn answer(status: &str, body: &[u8]) -> std::result::Result<String, String> {
    let (port, _) = serve_reply(http_reply(status, "", body));
    let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .no_proxy()
        .build()
        .expect("a client");
    let read = async {
        let resp = client
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .expect("the loopback answers");
        VllmTranscriber::new("http://unused", "model")
            .extract_text(resp)
            .await
    };
    tokio::time::timeout(Duration::from_secs(60), read)
        .await
        .expect("the read ended")
        .map_err(|error| error.to_string().chars().take(160).collect())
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
    match answer("200 OK", &body).await {
        Ok(text) => panic!("a transcript of {} bytes came back", text.len()),
        Err(shown) => assert!(shown.contains("TRUNCATED"), "not the cap note: {shown}"),
    }
}

/// A byte that is not UTF-8 in a success body is an error, not a replacement
/// character in the transcript.
#[tokio::test]
async fn a_malformed_utf8_byte_in_a_success_body_is_an_error() {
    match answer("200 OK", b"{\"text\":\"a\xffb\"}").await {
        Ok(text) => panic!("a transcript came back: {text}"),
        Err(shown) => assert!(shown.contains("UTF-8"), "{shown}"),
    }
}

/// An error answer in plain text is shown as it came, with the status.
#[tokio::test]
async fn a_plain_text_error_answer_is_shown() {
    match answer("500 Internal Server Error", b"upstream is down").await {
        Ok(text) => panic!("an error status came back as text: {text}"),
        Err(shown) => assert!(
            shown.contains("500") && shown.contains("upstream is down"),
            "{shown}"
        ),
    }
}

/// An error answer over the cap is refused too.
#[tokio::test]
async fn an_error_answer_over_the_cap_is_refused() {
    match answer("500 Internal Server Error", &vec![b'x'; CAP + 1]).await {
        Ok(text) => panic!("an error status came back as {} bytes of text", text.len()),
        Err(shown) => assert!(shown.contains("TRUNCATED"), "not the cap note: {shown}"),
    }
}
