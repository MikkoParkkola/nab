//! MIK-11453 part C: the answer to a `nab submit` POST is turned into text by
//! the same rule as a fetched page: a byte-order mark, then the charset the
//! server names, then an HTML meta declaration, then UTF-8. The form and its
//! answer are served by the local proxy fixture; no real host is contacted.

#![allow(deprecated)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::bench::{Bench, ORIGIN_URL, PROXY_ENV_VARS, http_bytes_response};
use common::{nab_in, offline_profile};

const FORM: &str = r#"<html><body><form method="get" action="/result"><input name="q" value="v"></form></body></html>"#;

const READABLE: &str = "The café serves \u{201c}quoted\u{201d} specials.";

/// Serves the form at `/form` and, for every other path, `body` under
/// `content_type`.
fn bench(content_type: &'static str, body: Vec<u8>) -> Bench {
    Bench::with_handler(Arc::new(move |request: &str| {
        let line = request.lines().next().unwrap_or_default();
        if line.contains("/form ") {
            return http_bytes_response("200 OK", Some("text/html"), FORM.as_bytes());
        }
        http_bytes_response("200 OK", Some(content_type), &body)
    }))
}

/// An answer in windows-1252 bytes (0xE9 is e with an acute accent, 0x93 and
/// 0x94 are curly quotes) with `head` inside its head element.
fn reply(head: &str) -> Vec<u8> {
    let mut page = format!("<html><head>{head}</head><body><p>The caf").into_bytes();
    page.extend_from_slice(b"\xE9 serves \x93quoted\x94 specials.</p></body></html>");
    page
}

/// What `nab submit` prints for the form page behind `bench`.
fn submit(bench: &Bench) -> String {
    let profile = offline_profile();
    let mut run = nab_in(&profile);
    for name in PROXY_ENV_VARS {
        run.env_remove(name);
    }
    run.env("HTTP_PROXY", bench.url());
    run.args(["submit", "--cookies", "none"]);
    run.arg(format!("{ORIGIN_URL}/form"));
    run.timeout(Duration::from_secs(60));
    let done = run.output().expect("nab runs");
    String::from_utf8_lossy(&done.stdout).into_owned()
}

/// The answer declares its charset only in a meta element and the server names
/// none: the text comes out readable.
#[test]
fn a_reply_with_a_meta_charset_is_decoded() {
    let out = submit(&bench(
        "text/html",
        reply(r#"<meta charset="windows-1252">"#),
    ));
    assert!(out.contains(READABLE), "not decoded: {out}");
}

/// The server names the charset: the header decides. Submit already followed
/// this rule, so this is a control that must stay green.
#[test]
fn a_reply_with_a_header_charset_is_decoded() {
    let out = submit(&bench("text/html; charset=windows-1252", reply("")));
    assert!(out.contains(READABLE), "not decoded: {out}");
}

/// A header that says UTF-8 beats a meta that says something else.
#[test]
fn an_explicit_utf8_header_beats_a_legacy_meta_in_a_reply() {
    let body = "<html><head><meta charset=\"windows-1252\"></head><body><p>The café serves \u{201c}quoted\u{201d} specials.</p></body></html>";
    let out = submit(&bench("text/html; charset=utf-8", body.as_bytes().to_vec()));
    assert!(out.contains(READABLE), "not decoded: {out}");
}

/// With no declaration anywhere, an invalid byte is still replaced.
#[test]
fn an_invalid_byte_in_a_reply_is_still_replaced() {
    let out = submit(&bench(
        "text/html",
        b"<html><body><p>Broken \xFF byte.</p></body></html>".to_vec(),
    ));
    assert!(out.contains("Broken \u{fffd} byte"), "{out}");
}
