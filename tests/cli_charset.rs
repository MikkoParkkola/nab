// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11453 CHS.1: a page in a charset other than UTF-8 is printed readably by
//! `nab fetch`, in every output format. The bytes below are windows-1252: 0xE9
//! is an e with an acute accent and 0x93 / 0x94 are curly quotes (the quotes
//! are not ISO-8859-1, so a wrong decoder table fails the test). The page comes
//! from the hermetic bench proxy at a logical public origin.

#![allow(deprecated)] // cargo_bin deprecation — replacement not yet stable

mod common;

use std::time::Duration;

use common::bench::{Bench, ORIGIN_URL, Route};
use common::nab;

/// A long enough sentence for the article extractor to keep the paragraph.
const FILLER: &str = "and the sentence runs on a while so the extractor finds plenty of text here";

/// The page: a title and a paragraph, windows-1252 bytes, no declaration of its
/// own (only the header names the charset).
fn page() -> Vec<u8> {
    let mut page = Vec::new();
    page.extend_from_slice(
        b"<html><head><title>Caf\xE9 \x93menu\x94</title></head><body><article>",
    );
    page.extend_from_slice(
        b"<h1>Caf\xE9 \x93menu\x94</h1><p>The caf\xE9 serves \x93quoted\x94 specials, ",
    );
    page.extend_from_slice(FILLER.as_bytes());
    page.extend_from_slice(b".</p></article></body></html>");
    page
}

/// `nab fetch` of `/page` served as `content_type`, with `extra` arguments.
fn fetch(content_type: &'static str, extra: &[&str]) -> std::process::Output {
    let bench = Bench::routed(vec![Route::ok("/page", content_type, page())]);
    run(&bench, extra)
}

fn run(bench: &Bench, extra: &[&str]) -> std::process::Output {
    nab()
        .args(["fetch", "--cookies", "none", "--no-save", "--proxy"])
        .arg(bench.url())
        .args(extra)
        .arg(format!("{ORIGIN_URL}/page"))
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs")
}

fn readable(output: &std::process::Output, what: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{what}: {stdout}");
    assert!(stdout.contains("Café"), "{what}: not decoded: {stdout}");
    assert!(
        stdout.contains('\u{201c}') && stdout.contains('\u{201d}'),
        "{what}: the curly quotes are wrong: {stdout}"
    );
    assert!(
        !stdout.contains('\u{fffd}'),
        "{what}: a replacement character was printed: {stdout}"
    );
}

/// The server names the charset in `Content-Type`: every output format prints
/// the page readably.
#[test]
fn a_header_charset_is_honoured_in_every_output_format() {
    for format in ["full", "compact", "json"] {
        let output = fetch("text/html; charset=windows-1252", &["--format", format]);
        readable(&output, format);
    }
}

/// The raw print of the page text is decoded, and so is the text saved with
/// `-o`: a text page is written as the text it says, in UTF-8 (only a binary
/// body is saved as the bytes received).
#[test]
fn raw_html_prints_and_saves_the_decoded_text() {
    let output = fetch("text/html; charset=windows-1252", &["--raw-html"]);
    readable(&output, "--raw-html");

    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("page.html");
    let file_arg = file.to_str().expect("a UTF-8 path");
    let saved = fetch(
        "text/html; charset=windows-1252",
        &["--raw-html", "-o", file_arg],
    );
    assert!(saved.status.success(), "{saved:?}");
    let written = std::fs::read_to_string(&file).expect("the saved file is UTF-8 text");
    assert!(written.contains("Café"), "{written}");
    assert!(
        written.contains('\u{201c}') && written.contains('\u{201d}'),
        "{written}"
    );
    assert!(!written.contains('\u{fffd}'), "{written}");
}

/// `--batch` reads the page by the header charset too: its title and content.
#[test]
fn a_batch_fetch_decodes_the_page_and_its_title() {
    let route = Route::ok("/page", "text/html; charset=windows-1252", page());
    // A batch asks for robots.txt first; an answer that allows the page.
    let robots = Route::ok("/robots.txt", "text/plain", "User-agent: *\nAllow: /\n");
    let bench = Bench::routed(vec![route, robots]);
    let dir = tempfile::tempdir().expect("a directory");
    let list = dir.path().join("urls.txt");
    std::fs::write(&list, format!("{ORIGIN_URL}/page\n")).expect("the list");
    let batch = |extra: &[&str]| {
        nab()
            .args(["fetch", "--cookies", "none", "--no-save", "--proxy"])
            .arg(bench.url())
            .args(extra)
            .arg("--batch")
            .arg(&list)
            .timeout(Duration::from_secs(60))
            .output()
            .expect("nab runs")
    };
    // The page text is printed only with --body.
    let converted = batch(&["--body"]);
    readable(&converted, "--batch");
    let text = String::from_utf8_lossy(&converted.stdout);
    assert!(
        text.contains("The café serves \u{201c}quoted\u{201d} specials"),
        "the paragraph is missing: {text}"
    );

    // In JSON the title is its own field, apart from the page text.
    let json = batch(&["--format", "json"]);
    let stdout = String::from_utf8_lossy(&json.stdout);
    let entries: serde_json::Value =
        serde_json::from_str(&stdout[stdout.find('[').expect("a JSON array")..]).expect("JSON");
    assert_eq!(
        entries[0]["metadata"]["title"], "Café \u{201c}menu\u{201d}",
        "{stdout}"
    );

    // With --raw-html the page comes back as its HTML, decoded.
    let raw = batch(&["--body", "--raw-html"]);
    readable(&raw, "--batch --raw-html");
    let text = String::from_utf8_lossy(&raw.stdout);
    assert!(
        text.contains("<p>The café serves \u{201c}quoted\u{201d} specials"),
        "the raw HTML is missing: {text}"
    );
}

/// A UTF-8 page is unchanged: the same words in UTF-8 print as before.
#[test]
fn a_utf8_page_is_unchanged() {
    let body = format!(
        "<html><body><article><h1>Café</h1><p>The café serves \u{201c}quoted\u{201d} specials, {FILLER}.</p></article></body></html>"
    );
    let bench = Bench::routed(vec![Route::ok("/page", "text/html; charset=utf-8", body)]);
    readable(&run(&bench, &[]), "utf-8");
}

/// A UTF-8 body with an invalid byte still has it replaced, as before.
#[test]
fn an_invalid_utf8_byte_is_still_replaced() {
    let mut body = b"<html><body><article><h1>Title</h1><p>Broken \xFF byte, ".to_vec();
    body.extend_from_slice(FILLER.as_bytes());
    body.extend_from_slice(b".</p></article></body></html>");
    let bench = Bench::routed(vec![Route::ok("/page", "text/html; charset=utf-8", body)]);
    let output = run(&bench, &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("Broken \u{fffd} byte"), "{stdout}");
}

/// MIK-11453 part B: the page declares its charset only in a meta element and
/// the server names none: every output format prints it readably.
#[test]
fn a_meta_charset_is_honoured_when_the_header_names_none() {
    let mut meta_page = page();
    let at = meta_page
        .windows(6)
        .position(|window| window == b"<head>")
        .expect("a head")
        + 6;
    meta_page.splice(at..at, br#"<meta charset="windows-1252">"#.iter().copied());
    for format in ["full", "compact", "json"] {
        let bench = Bench::routed(vec![Route::ok("/page", "text/html", meta_page.clone())]);
        readable(&run(&bench, &["--format", format]), format);
    }
    // The same page behind a media type the server did not know: the body is
    // recognised as HTML by its bytes, and the meta still counts.
    let bench = Bench::routed(vec![Route::ok(
        "/page",
        "application/octet-stream",
        meta_page,
    )]);
    readable(&run(&bench, &[]), "sniffed as HTML");
}

/// A header that says UTF-8 beats a meta that says otherwise.
#[test]
fn an_explicit_utf8_header_beats_a_legacy_meta() {
    let body = format!(
        "<html><head><meta charset=\"windows-1252\"></head><body><article><h1>Café</h1><p>The café serves \u{201c}quoted\u{201d} specials, {FILLER}.</p></article></body></html>"
    );
    let bench = Bench::routed(vec![Route::ok("/page", "text/html; charset=utf-8", body)]);
    readable(&run(&bench, &[]), "utf-8 header, legacy meta");
}

/// With no declaration anywhere, an invalid byte is still replaced: the final
/// UTF-8 fallback (the test above sends an explicit UTF-8 header).
#[test]
fn an_invalid_utf8_byte_is_replaced_with_no_declaration_at_all() {
    let mut body = b"<html><body><article><h1>Title</h1><p>Broken \xFF byte, ".to_vec();
    body.extend_from_slice(FILLER.as_bytes());
    body.extend_from_slice(b".</p></article></body></html>");
    let bench = Bench::routed(vec![Route::ok("/page", "text/html", body)]);
    let output = run(&bench, &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("Broken \u{fffd} byte"), "{stdout}");
}
