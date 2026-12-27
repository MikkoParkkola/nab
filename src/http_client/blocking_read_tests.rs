// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11469 increment 4b: the blocking reader holds a body to the size cap.
//! It is driven with a blocking client built the way the JS bridge builds its
//! own, against the loopback server (the bridge itself refuses loopback URLs).

use std::io::Write;

use super::*;
use crate::test_loopback::{http_reply, serve_reply};

const CAP: usize = 4096;

fn fetch(port: u16) -> reqwest::blocking::Response {
    let client = crate::tls::blocking_builder(crate::tls::Alpn::Http1And2)
        .no_proxy()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .expect("a blocking client");
    client
        .get(format!("http://127.0.0.1:{port}/"))
        .send()
        .expect("the loopback answers")
}

fn refused_at(error: &anyhow::Error, cap: usize) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<BodyTooLarge>()
            .is_some_and(|refusal| refusal.cap == cap)
    })
}

fn gzipped(len: usize) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(&vec![b'a'; len]).unwrap();
    encoder.finish().unwrap()
}

/// A body of exactly the cap is whole.
#[test]
fn a_body_of_exactly_the_cap_is_whole() {
    let (port, _) = serve_reply(http_reply("200 OK", "", &vec![b'a'; CAP]));
    let text = read_text_capped_blocking(fetch(port), CAP).expect("the cap itself is allowed");
    assert_eq!(text.len(), CAP);
}

/// One byte over the cap is refused, naming the cap.
#[test]
fn a_body_one_byte_over_the_cap_is_refused() {
    let (port, _) = serve_reply(http_reply("200 OK", "", &vec![b'a'; CAP + 1]));
    let error = read_text_capped_blocking(fetch(port), CAP).expect_err("one byte too many");
    assert!(refused_at(&error, CAP), "{error:#}");
}

/// The count is of the decoded bytes: a tiny gzip body that inflates past the
/// cap is refused, and one that inflates to exactly the cap is whole.
#[test]
fn the_cap_counts_the_decoded_bytes() {
    let gzip_header = "Content-Encoding: gzip\r\n";
    let (port, _) = serve_reply(http_reply("200 OK", gzip_header, &gzipped(CAP)));
    let text = read_text_capped_blocking(fetch(port), CAP).expect("inflates to the cap");
    assert_eq!(text.len(), CAP);

    let (port, _) = serve_reply(http_reply("200 OK", gzip_header, &gzipped(CAP + 1)));
    let error = read_text_capped_blocking(fetch(port), CAP).expect_err("inflates past the cap");
    assert!(refused_at(&error, CAP), "{error:#}");
}

/// A transfer that ends early, below the cap, is an error, not a short text.
#[test]
fn a_transfer_cut_short_is_an_error() {
    let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nabc".to_vec();
    let (port, _) = serve_reply(reply);
    let result = read_text_capped_blocking(fetch(port), CAP);
    assert!(result.is_err(), "a cut transfer came back as {result:?}");
}

/// A read error carries no request URL (it may hold a form's fields or a
/// token): the connection drops in the middle of the body, and the marker the
/// request path held is in none of the renderings.
#[test]
fn a_read_error_carries_no_url() {
    let marker = "secret-marker-9b2e";
    let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nabc".to_vec();
    let (port, _) = serve_reply(reply);
    let client = crate::tls::blocking_builder(crate::tls::Alpn::Http1And2)
        .no_proxy()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .expect("a blocking client");
    let reply = client
        .get(format!("http://127.0.0.1:{port}/{marker}"))
        .send()
        .expect("the loopback answers");
    let error = read_text_capped_blocking(reply, CAP).expect_err("the body is cut short");
    for shown in [format!("{error:#}"), format!("{error:?}")] {
        assert!(!shown.contains(marker), "the URL is in the error: {shown}");
    }
}

/// The text is decoded by the declared charset, as the other readers do.
#[test]
fn the_text_is_decoded_by_the_declared_charset() {
    let (port, _) = serve_reply(http_reply(
        "200 OK",
        "Content-Type: text/html; charset=iso-8859-1\r\n",
        b"caf\xe9",
    ));
    let text = read_text_capped_blocking(fetch(port), CAP).expect("reads");
    assert_eq!(text, "café");
}
