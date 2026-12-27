// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11469 increment 3b: the impersonation client reads its body under the
//! size cap. The reader runs against a real wreq response from a loopback
//! server, so the decompression and framing are wreq's own.

use std::io::Write;
use std::time::Duration;

use super::*;
use crate::http_client::BodyTooLarge;
use crate::test_loopback::{http_reply, serve_reply, serve_stalling};

const CAP: usize = 4096;

async fn get(port: u16, path: &str) -> rquest::Response {
    rquest::Client::new()
        .get(format!("http://127.0.0.1:{port}/{path}"))
        .send()
        .await
        .expect("the loopback answers")
}

fn is_too_large(error: &anyhow::Error, cap: usize) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<BodyTooLarge>()
            .is_some_and(|refused| refused.cap == cap)
    })
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

/// A refused frame leaves the buffer as it was; a frame that fits to the byte
/// is kept. Kills the check-after-append mutant.
#[test]
fn a_refused_frame_leaves_the_buffer_unchanged() {
    let mut buf = vec![b'x'; 6];
    let error = push_frame(&mut buf, &[b'y'; 5], 10).expect_err("11 bytes over a 10 byte cap");
    assert!(is_too_large(&error, 10), "{error:#}");
    assert_eq!(buf, vec![b'x'; 6], "a refused frame left bytes behind");
    push_frame(&mut buf, &[b'y'; 4], 10).expect("6 + 4 is the cap");
    assert_eq!(buf.len(), 10);
}

/// A body of exactly the cap is read whole.
#[tokio::test]
async fn a_body_of_exactly_the_cap_is_whole() {
    let (port, _) = serve_reply(http_reply("200 OK", "", &vec![b'a'; CAP]));
    let text = read_text_capped_wreq(get(port, "").await, CAP)
        .await
        .expect("the cap itself is allowed");
    assert_eq!(text.len(), CAP);
}

/// One byte over the cap is refused, naming the cap.
#[tokio::test]
async fn a_body_one_byte_over_the_cap_is_refused() {
    let (port, _) = serve_reply(http_reply("200 OK", "", &vec![b'a'; CAP + 1]));
    let error = read_text_capped_wreq(get(port, "").await, CAP)
        .await
        .expect_err("one byte too many");
    assert!(is_too_large(&error, CAP), "{error:#}");
}

/// The count is of the DECODED bytes: a tiny gzip body that inflates to
/// exactly the cap is whole, and one that inflates to cap + 1 is refused,
/// whatever its Content-Length says.
#[tokio::test]
async fn the_cap_counts_the_decompressed_bytes() {
    let whole = gzip(&vec![b'a'; CAP]);
    assert!(whole.len() < CAP / 8, "the wire body must be tiny");
    let (port, _) = serve_reply(http_reply("200 OK", "Content-Encoding: gzip\r\n", &whole));
    let text = read_text_capped_wreq(get(port, "").await, CAP)
        .await
        .expect("inflates to the cap");
    assert_eq!(text.len(), CAP);

    let over = gzip(&vec![b'a'; CAP + 1]);
    let (port, _) = serve_reply(http_reply("200 OK", "Content-Encoding: gzip\r\n", &over));
    let error = read_text_capped_wreq(get(port, "").await, CAP)
        .await
        .expect_err("inflates past the cap");
    assert!(is_too_large(&error, CAP), "{error:#}");
}

/// A body with no end that passes the cap is refused promptly: the read does
/// not wait for the end of the body.
#[tokio::test]
async fn a_body_that_stalls_past_the_cap_is_refused_promptly() {
    let (port, _) = serve_stalling(CAP + 1);
    let read = tokio::time::timeout(
        Duration::from_secs(20),
        read_text_capped_wreq(get(port, "").await, CAP),
    )
    .await
    .expect("the cap ended the read; waiting for the end of the body did not");
    let error = read.expect_err("the body passed the cap");
    assert!(is_too_large(&error, CAP), "{error:#}");
}

/// The text is decoded by the page rule: a declared Latin-1 charset is read as
/// Latin-1, not as broken UTF-8.
#[tokio::test]
async fn the_text_is_decoded_by_the_declared_charset() {
    let (port, _) = serve_reply(http_reply(
        "200 OK",
        "Content-Type: text/html; charset=iso-8859-1\r\n",
        b"caf\xe9",
    ));
    let text = read_text_capped_wreq(get(port, "").await, CAP)
        .await
        .expect("reads");
    assert_eq!(text, "café");
}

/// A body read error that holds the request URI is shown without it, in any
/// rendering of its chain. The test first proves the error DOES hold the marker
/// (so it fails when `read_failure` stops stripping).
#[tokio::test]
async fn a_read_error_carries_no_url() {
    let marker = "secret-marker-7f3a";
    let raw = rquest::Client::new()
        .get("http://127.0.0.1:1/")
        .send()
        .await
        .expect_err("nothing listens on port 1")
        .with_uri(format!("http://127.0.0.1:1/{marker}").parse().unwrap());
    assert!(
        format!("{raw}").contains(marker),
        "the setup holds no URL: {raw}"
    );
    let error = read_failure(raw);
    for shown in [format!("{error:#}"), format!("{error:?}")] {
        assert!(!shown.contains(marker), "the URL is in the error: {shown}");
    }
}
