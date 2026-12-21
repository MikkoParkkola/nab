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
