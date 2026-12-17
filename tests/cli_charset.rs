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

/// Every string held under a key named `title`, anywhere in `value`.
fn collect_titles(value: &serde_json::Value, found: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, inner) in map {
                match (key.as_str(), inner) {
                    ("title", serde_json::Value::String(text)) => found.push(text.clone()),
                    _ => collect_titles(inner, found),
                }
            }
        }
        serde_json::Value::Array(items) => {
            items.iter().for_each(|item| collect_titles(item, found))
        }
        _ => {}
    }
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
    let output = nab()
        .args(["fetch", "--cookies", "none", "--no-save", "--proxy"])
        .arg(bench.url())
        .arg("--batch")
        .arg(&list)
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs");
    readable(&output, "--batch");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Café \u{201c}menu\u{201d}"), "{stdout}");

    // In JSON the title is its own field, apart from the page text.
    let json = nab()
        .args([
            "fetch",
            "--cookies",
            "none",
            "--no-save",
            "--format",
            "json",
            "--proxy",
        ])
        .arg(bench.url())
        .arg("--batch")
        .arg(&list)
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs");
    let stdout = String::from_utf8_lossy(&json.stdout);
    let mut titles = Vec::new();
    for value in serde_json::Deserializer::from_str(&stdout).into_iter::<serde_json::Value>() {
        collect_titles(&value.expect("JSON output"), &mut titles);
    }
    assert!(
        titles
            .iter()
            .any(|title| title == "Café \u{201c}menu\u{201d}"),
        "titles {titles:?} in {stdout}"
    );

    let raw = nab()
        .args([
            "fetch",
            "--cookies",
            "none",
            "--no-save",
            "--raw-html",
            "--proxy",
        ])
        .arg(bench.url())
        .arg("--batch")
        .arg(&list)
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs");
    readable(&raw, "--batch --raw-html");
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
