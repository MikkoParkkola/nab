// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11469: reading a body under the size cap. `read_bytes_capped` and
//! `read_text_capped` refuse a body over `DEFAULT_MAX_BODY_SIZE` with the typed
//! `BodyTooLarge`, count as they read (a body with no `Content-Length` that
//! never ends is refused once ONE byte past the cap has arrived, not waited
//! for; a body that stalls at exactly the cap is still waited for), and decode
//! by the one page rule (`decode_body`: a byte-order mark, else the
//! `Content-Type` charset, else UTF-8).

use std::time::Duration;

use super::*;
use crate::test_loopback::{http_reply, serve_reply, serve_stalling};

const CAP: usize = DEFAULT_MAX_BODY_SIZE;

async fn get(port: u16) -> Response {
    crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .no_proxy()
        .build()
        .expect("a client")
        .get(format!("http://127.0.0.1:{port}/"))
        .send()
        .await
        .expect("the loopback server answers")
}

fn is_too_large(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<BodyTooLarge>().is_some())
}

/// A body of exactly the cap is whole; one byte more is refused, and the
/// refusal is the typed error, whose text is the cap note users already see.
#[tokio::test]
async fn the_cap_is_exact() {
    let (port, _) = serve_reply(http_reply("200 OK", "", &vec![b'x'; CAP]));
    let bytes = read_bytes_capped(get(port).await)
        .await
        .expect("a body of exactly the cap is whole");
    assert_eq!(bytes.len(), CAP);

    let (port, _) = serve_reply(http_reply("200 OK", "", &vec![b'x'; CAP + 1]));
    let error = read_bytes_capped(get(port).await)
        .await
        .expect_err("a body one byte over the cap is refused");
    assert!(is_too_large(&error), "not the typed refusal: {error:#}");
    assert!(
        format!("{error:#}").contains("TRUNCATED"),
        "not the cap note: {error:#}"
    );

    let (port, _) = serve_reply(http_reply("200 OK", "", &vec![b'x'; CAP + 1]));
    let error = read_text_capped(get(port).await)
        .await
        .expect_err("the text read refuses it too");
    assert!(is_too_large(&error), "not the typed refusal: {error:#}");
}

/// The text read decodes by the one page rule: a byte-order mark, else the
/// charset of the `Content-Type`, and as UTF-8 when it names none.
#[tokio::test]
async fn the_text_read_decodes_by_the_charset_as_before() {
    let latin1 = "Content-Type: text/html; charset=iso-8859-1\r\n";
    let (port, _) = serve_reply(http_reply("200 OK", latin1, b"caf\xE9"));
    assert_eq!(
        read_text_capped(get(port).await).await.unwrap(),
        "caf\u{e9}"
    );

    let (port, _) = serve_reply(http_reply("200 OK", "", "caf\u{e9}".as_bytes()));
    assert_eq!(
        read_text_capped(get(port).await).await.unwrap(),
        "caf\u{e9}"
    );

    // A byte-order mark is dropped, whatever the header says.
    let (port, _) = serve_reply(http_reply("200 OK", "", b"\xEF\xBB\xBFhi"));
    assert_eq!(read_text_capped(get(port).await).await.unwrap(), "hi");

    // A charset label nobody knows reads as UTF-8, as the header-less case does.
    let unknown = "Content-Type: text/html; charset=no-such-charset-9\r\n";
    let (port, _) = serve_reply(http_reply("200 OK", unknown, "caf\u{e9}".as_bytes()));
    assert_eq!(
        read_text_capped(get(port).await).await.unwrap(),
        "caf\u{e9}"
    );
}

/// A body with no `Content-Length` that sends one byte past the cap and then
/// never ends is refused at the cap: the reader counts as it reads. A reader
/// that waits for the end of the body (or reads it all before counting) waits
/// for the deadline instead and fails here.
#[tokio::test]
async fn a_body_that_never_ends_is_refused_at_the_cap() {
    let (port, _) = serve_stalling(CAP + 1);
    let read = tokio::time::timeout(Duration::from_secs(20), read_bytes_capped(get(port).await))
        .await
        .expect("the cap ended the read; waiting for the end of the body did not");
    let error = read.expect_err("the body passed the cap");
    assert!(is_too_large(&error), "not the typed refusal: {error:#}");
}

/// The first site on the helpers (MIK-11469 increment 1): `fetch_text`, and
/// with it every caller, refuses a body over the cap instead of reading it
/// whole; a body of exactly the cap is still returned.
#[tokio::test]
async fn fetch_text_refuses_a_body_over_the_cap() {
    let client = AcceleratedClient::new().unwrap();

    let (port, _) = serve_reply(http_reply("200 OK", "", &vec![b'x'; CAP]));
    let text = client
        .fetch_text(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect("a body of exactly the cap is whole");
    assert_eq!(text.len(), CAP);

    let (port, _) = serve_reply(http_reply("200 OK", "", &vec![b'x'; CAP + 1]));
    let error = client
        .fetch_text(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect_err("a body over the cap is refused");
    assert!(is_too_large(&error), "not the typed refusal: {error:#}");
}

/// The boundary, one outcome: a body that stalls after exactly the cap bytes
/// is not known to be over the cap, and its end has not come. The read keeps
/// waiting: a full second after the server has written all of the cap, the
/// read has neither ended nor reported a cut. (A reader that refuses at the
/// cap itself, `>=` for `>`, ends as soon as it has read the cap; the loopback
/// delivers 10 MiB well inside that second.)
#[tokio::test]
async fn a_stall_after_exactly_the_cap_is_neither_a_cut_nor_an_end() {
    let (port, written) = serve_stalling(CAP);
    let read = tokio::spawn(read_bytes_capped(get(port).await));
    for _ in 0..300 {
        if written.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        written.load(std::sync::atomic::Ordering::SeqCst),
        "the server never finished writing the cap"
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !read.is_finished(),
        "the read ended at exactly the cap (a cut or an end it was never given)"
    );
    read.abort();
}

// A read error carries no URL. The URL of a form's GET holds its fields and a
// login URL can hold a token, so an error out of the helper must not name them
// (PR 619 made the login reads sanitise their errors; the helper keeps that).
// It holds because the helper reads the body with `Response::chunk`, whose
// errors reqwest builds without the URL; `Response::bytes` and `text` attach it
// (reqwest 0.13.5, src/async_impl/response.rs: chunk at 316, do_bytes at 435).
// If a reqwest bump makes these fail, `chunk` now attaches the URL: check that
// before touching the tests.
// So these tests fail if the body is ever read with `bytes()` or `text()`
// again; the `without_url` in the helper is a second guard, not what they pin.

const SENTINEL: &str = "sentinel-token-5e1c";

/// GETs `/?token=<SENTINEL>` from `port` through a client with a timeout.
async fn get_with_token(port: u16, timeout: Duration) -> Response {
    crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .no_proxy()
        .timeout(timeout)
        .build()
        .expect("a client")
        .get(format!("http://127.0.0.1:{port}/?token={SENTINEL}"))
        .send()
        .await
        .expect("the head arrives")
}

fn names_no_url(error: &anyhow::Error, port: u16) -> bool {
    let text = format!("{error:#}");
    let urls_inside = error.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|inner| inner.url().is_some())
    });
    !urls_inside && !text.contains(SENTINEL) && !text.contains(&format!("127.0.0.1:{port}"))
}

/// A timeout during the body is an error that does not name the URL.
#[tokio::test]
async fn a_timeout_during_the_body_names_no_url() {
    let (port, _) = serve_stalling(1000);
    let response = get_with_token(port, Duration::from_secs(2)).await;
    let error = read_bytes_capped(response)
        .await
        .expect_err("the body never ends");
    let timed_out = error.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(reqwest::Error::is_timeout)
    });
    assert!(timed_out, "not the timeout: {error:#}");
    assert!(names_no_url(&error, port), "the URL is in: {error:#}");
}

/// A body the server cuts short (it promises 5000 bytes, sends six, closes)
/// is an error that does not name the URL.
#[tokio::test]
async fn a_body_cut_short_names_no_url() {
    let promise = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 5000\r\nConnection: close\r\n\r\n<html>";
    let (port, _) = serve_reply(promise.as_bytes().to_vec());
    let response = get_with_token(port, Duration::from_secs(10)).await;
    let error = read_text_capped(response)
        .await
        .expect_err("the reply ends before its length");
    assert!(names_no_url(&error, port), "the URL is in: {error:#}");
}

/// MIK-11469 inc 3: the cap a caller names is the cap that applies, and the
/// refusal names it. A body of that cap is whole; one byte more is refused
/// with the caller's number, not the page cap. (A characterization test of
/// the parameter: its proof is the mutant that ignores the argument.)
#[tokio::test]
async fn the_cap_a_caller_names_is_the_cap_that_applies() {
    let cap = 1024 * 1024;
    let whole = vec![b'x'; cap];
    let (port, _) = serve_reply(http_reply("200 OK", "", &whole));
    let body = read_bytes_capped_to(get(port).await, cap).await.unwrap();
    assert_eq!(body.len(), cap);

    let over = vec![b'x'; cap + 1];
    let (port, _) = serve_reply(http_reply("200 OK", "", &over));
    let error = read_bytes_capped_to(get(port).await, cap)
        .await
        .expect_err("one byte over the named cap");
    let named = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<BodyTooLarge>())
        .map(|too_large| too_large.cap);
    assert_eq!(named, Some(cap), "{error:#}");
}
