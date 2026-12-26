// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11459 NDC.4: `nab fetch --batch` and `nab context` print the conversion's
//! notices (today the lookalike-link warning) on stderr, one line each, labelled
//! with the entry or source number the output itself uses, and never in the
//! body. The pages come from the hermetic bench proxy at a logical public
//! origin; the lookalike anchor is never fetched.

mod common;

use std::process::Output;
use std::time::Duration;

use common::bench::{Bench, Handler, ORIGIN_URL, PROXY_ENV_VARS, Route, http_bytes_response};
use common::nab;

/// A page with a link to a punycode lookalike of apple.com and a marker word.
fn lookalike_page(marker: &str) -> String {
    format!(
        "<html><head><title>{marker}</title></head><body>\
         <p>Ordinary words so the extractor keeps the page {marker}.</p>\
         <p>More ordinary words on the same page, enough to be an article.</p>\
         <a href=\"http://xn--pple-43d.com/login\">Sign in</a></body></html>"
    )
}

/// The same page without the anchor.
fn clean_page(marker: &str) -> String {
    format!(
        "<html><head><title>{marker}</title></head><body>\
         <p>Ordinary words so the extractor keeps the page {marker}.</p>\
         <p>More ordinary words on the same page, enough to be an article.</p>\
         </body></html>"
    )
}

/// A bench with a clean page at /clean, a lookalike page at /look and a robots
/// file that allows both (a batch asks for it first).
fn bench() -> Bench {
    Bench::routed(vec![
        Route::html("/clean", clean_page("CLEAN-MARKER")),
        Route::html("/look", lookalike_page("LOOK-MARKER")),
        Route::ok("/robots.txt", "text/plain", "User-agent: *\nAllow: /\n"),
    ])
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The stderr lines that carry the warning (they name the real domain).
fn warning_lines(stderr: &str) -> Vec<&str> {
    stderr
        .lines()
        .filter(|line| line.contains("apple.com"))
        .collect()
}

/// Runs `nab fetch --batch` over the given paths of the bench's origin; the
/// first path is entry 1, the second entry 2.
fn batch(bench: &Bench, paths: &[&str], extra: &[&str]) -> Output {
    let dir = tempfile::tempdir().expect("a directory");
    let list = dir.path().join("urls.txt");
    let urls: Vec<String> = paths.iter().map(|p| format!("{ORIGIN_URL}{p}\n")).collect();
    std::fs::write(&list, urls.concat()).expect("the list");
    let mut command = nab();
    command.timeout(Duration::from_secs(60));
    command.args(["fetch", "--batch"]).arg(&list);
    command.args(["--cookies", "none", "--no-save"]);
    command.arg("--proxy").arg(bench.url());
    command.args(extra);
    command.output().expect("nab runs")
}

/// The batch prints the warning once, on stderr, labelled with the entry number
/// of the page that holds the link; the JSON on stdout carries no warning text,
/// and the clean page was converted and has none.
#[test]
fn a_batch_warns_on_stderr_about_the_entry_with_a_lookalike_link() {
    let bench = bench();
    let output = batch(&bench, &["/clean", "/look"], &["--format", "json"]);
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "stderr: {stderr}");
    let entries: serde_json::Value =
        serde_json::from_str(&stdout).expect("stdout is one JSON value");
    let entries = entries.as_array().expect("an array");
    assert_eq!(entries.len(), 2, "{stdout}");
    // Both pages were converted: the page text is in the markdown field of its
    // own entry, and no HTML tag of the source survived into it.
    for (entry, marker) in [(&entries[0], "CLEAN-MARKER"), (&entries[1], "LOOK-MARKER")] {
        let markdown = entry["markdown"].as_str().expect("a markdown field");
        assert!(markdown.contains(marker), "{entry}");
        assert!(!markdown.contains("<p>"), "not converted: {entry}");
    }
    assert!(
        !stdout.contains("apple.com"),
        "the warning is in the body: {stdout}"
    );
    let lines = warning_lines(&stderr);
    assert_eq!(lines.len(), 1, "one warning expected: {stderr}");
    assert!(
        lines[0].starts_with("⚠️  entry 2: "),
        "wrong label: {}",
        lines[0]
    );
    assert!(
        !stderr.contains("xn--pple-43d"),
        "the lookalike host was printed: {stderr}"
    );
    assert!(
        !lines[0].contains(ORIGIN_URL),
        "a URL was printed in the label: {}",
        lines[0]
    );
}

/// A raw-HTML batch skips the conversion, so it has no notice to print.
#[test]
fn a_raw_html_batch_prints_no_conversion_warning() {
    let bench = bench();
    let output = batch(
        &bench,
        &["/clean", "/look"],
        &["--format", "json", "--raw-html"],
    );
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "stderr: {stderr}");
    // The entry keeps the page as sent: its tags are still in the markdown
    // field, so no conversion ran, and none made a notice.
    let entries: serde_json::Value =
        serde_json::from_str(&stdout).expect("stdout is one JSON value");
    let markdown = entries[1]["markdown"].as_str().expect("a markdown field");
    assert!(
        markdown.contains("<p>") && markdown.contains("LOOK-MARKER"),
        "{stdout}"
    );
    assert!(warning_lines(&stderr).is_empty(), "{stderr}");
}

/// Two entries with a lookalike link, the first answered late: the two warnings
/// come out whole, each labelled with its own position in the list, whichever
/// entry finishes first.
#[test]
fn batch_warnings_keep_their_entry_numbers_when_the_entries_finish_out_of_order() {
    let handler: Handler = std::sync::Arc::new(|request: &str| {
        let first = request.lines().next().unwrap_or_default();
        if first.contains("/robots.txt ") {
            return http_bytes_response("200 OK", Some("text/plain"), b"User-agent: *\nAllow: /\n");
        }
        if first.contains("/slow ") {
            std::thread::sleep(Duration::from_millis(1500));
        }
        http_bytes_response(
            "200 OK",
            Some("text/html"),
            lookalike_page("BOTH-MARKER").as_bytes(),
        )
    });
    let bench = Bench::with_handler(handler);
    let output = batch(&bench, &["/slow", "/fast"], &["--format", "json"]);
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "stderr: {stderr}");
    let entries: serde_json::Value =
        serde_json::from_str(&stdout).expect("stdout is one JSON value");
    assert_eq!(entries.as_array().map(Vec::len), Some(2), "{stdout}");
    let mut lines = warning_lines(&stderr);
    lines.sort_unstable();
    assert_eq!(lines.len(), 2, "two warnings expected: {stderr}");
    assert!(lines[0].starts_with("⚠️  entry 1: "), "{lines:?}");
    assert!(lines[1].starts_with("⚠️  entry 2: "), "{lines:?}");
    // Each line is whole: one notice, no other text of the other entry in it.
    for line in &lines {
        assert_eq!(line.matches("apple.com").count(), 1, "{line}");
        assert_eq!(line.matches("entry ").count(), 1, "{line}");
    }
}

fn context(bench: &Bench) -> Output {
    let mut command = nab();
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    command.env("HTTP_PROXY", bench.url());
    command.args(["context", "--cookies", "none"]);
    command.arg(format!("{ORIGIN_URL}/clean"));
    command.arg(format!("{ORIGIN_URL}/look"));
    command.timeout(Duration::from_secs(60));
    command.output().expect("nab runs")
}

/// `nab context` prints the warning once on stderr, labelled with the source
/// number the combined document uses for that page, never in the document.
#[test]
fn context_warns_on_stderr_about_the_source_with_a_lookalike_link() {
    let bench = bench();
    let output = context(&bench);
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "stderr: {stderr}");
    // Both pages are in the document, in order, under their source numbers.
    assert!(stdout.contains("CLEAN-MARKER"), "{stdout}");
    assert!(stdout.contains("LOOK-MARKER"), "{stdout}");
    assert!(stdout.contains("## Source 2"), "{stdout}");
    assert!(
        !stdout.contains("apple.com"),
        "the warning is in the document: {stdout}"
    );
    let lines = warning_lines(&stderr);
    assert_eq!(lines.len(), 1, "one warning expected: {stderr}");
    assert!(
        lines[0].starts_with("⚠️  source 2: "),
        "wrong label: {}",
        lines[0]
    );
    assert!(
        !stderr.contains("xn--pple-43d"),
        "the lookalike host was printed: {stderr}"
    );
}

/// MIK-11447: a batch entry whose body is a PDF that no reader can read is an
/// error entry, not the raw bytes shown as text. Two ways to be a PDF are
/// tried (the media type with a parameter, and the media type alone); a body
/// that only has `%PDF-` after its first byte is not a PDF and stays text.
#[test]
fn a_batch_entry_for_a_pdf_no_reader_can_read_is_an_error_and_not_raw_text() {
    let bench = Bench::routed(vec![
        Route::ok("/plain-pdf", "application/pdf", "RAW-ONE not a pdf at all"),
        Route::ok(
            "/param-pdf",
            "Application/PDF; charset=binary",
            "RAW-TWO not a pdf either",
        ),
        Route::ok("/late-magic", "text/plain", " %PDF- RAW-THREE is only text"),
        Route::ok("/robots.txt", "text/plain", "User-agent: *\nAllow: /\n"),
    ]);
    let output = batch(
        &bench,
        &["/plain-pdf", "/param-pdf", "/late-magic"],
        &["--format", "json"],
    );
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    let entries: serde_json::Value =
        serde_json::from_str(&stdout).expect("stdout is one JSON value");
    let entries = entries.as_array().expect("an array");
    assert_eq!(entries.len(), 3, "{stdout}");
    for entry in &entries[..2] {
        assert!(entry["error"].is_string(), "not an error entry: {entry}");
        assert!(
            !entry.to_string().contains("RAW-"),
            "the raw bytes were shown as text: {entry}"
        );
    }
    let markdown = entries[2]["markdown"].as_str().expect("text stays text");
    assert!(markdown.contains("RAW-THREE"), "{stdout} / {stderr}");
}

/// MIK-11447, pdf build: a PDF the full reader cannot open still gives a batch
/// entry with text, and the notice that says so is printed on stderr under the
/// entry's number and kept out of the entry's text.
#[cfg(feature = "pdf")]
#[test]
fn a_batch_prints_the_fallback_notice_for_a_pdf_the_full_reader_cannot_open() {
    let mut cut = b"%PDF-1.4\n".to_vec();
    cut.resize(100, b'%');
    let bench = Bench::routed(vec![
        Route::ok("/cut", "application/pdf", cut),
        Route::ok("/robots.txt", "text/plain", "User-agent: *\nAllow: /\n"),
    ]);
    let output = batch(&bench, &["/cut"], &["--format", "json"]);
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    let entries: serde_json::Value =
        serde_json::from_str(&stdout).expect("stdout is one JSON value");
    assert!(entries[0]["markdown"].is_string(), "{stdout}");
    assert!(
        !stdout.contains("The full PDF reader"),
        "the notice is in the entry: {stdout}"
    );
    let lines: Vec<_> = stderr
        .lines()
        .filter(|line| line.starts_with("⚠️  entry 1: The full PDF reader could not read"))
        .collect();
    assert_eq!(lines.len(), 1, "one notice line expected: {stderr}");
    if std::env::var_os("NAB_REQUIRE_PDFIUM").is_some() {
        assert!(lines[0].contains("Failed to parse PDF"), "{}", lines[0]);
    }
}

/// MIK-11447: a HEAD request has no body to convert, so a batch HEAD of a
/// PDF address stays a success entry with its status, never a conversion
/// error.
#[test]
fn a_batch_head_request_for_a_pdf_address_is_a_success_entry() {
    // The routed bench answers GET only, so this server answers a HEAD itself:
    // a PDF media type and no body, as a real server would.
    let handler: Handler = std::sync::Arc::new(|request: &str| {
        let first = request.lines().next().unwrap_or_default();
        if first.contains("/robots.txt ") {
            return http_bytes_response("200 OK", Some("text/plain"), b"User-agent: *\nAllow: /\n");
        }
        http_bytes_response("200 OK", Some("application/pdf"), b"")
    });
    let bench = Bench::with_handler(handler);
    let output = batch(&bench, &["/doc.pdf"], &["--format", "json", "-X", "HEAD"]);
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    let entries: serde_json::Value =
        serde_json::from_str(&stdout).expect("stdout is one JSON value");
    assert!(
        entries[0]["error"].is_null(),
        "a HEAD became an error entry: {stdout} / {stderr}"
    );
    assert_eq!(entries[0]["status"], 200, "{stdout}");
}
