//! MIK-11459 NDC.4: `nab fetch --batch` and `nab context` print the conversion's
//! notices (today the lookalike-link warning) on stderr, one line each, labelled
//! with the entry or source number the output itself uses, and never in the
//! body. The pages come from the hermetic bench proxy at a logical public
//! origin; the lookalike anchor is never fetched.

mod common;

use std::process::Output;
use std::time::Duration;

use common::bench::{Bench, ORIGIN_URL, PROXY_ENV_VARS, Route};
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

/// Runs `nab fetch --batch` over the two pages, the clean one as entry 1 and
/// the lookalike one as entry 2.
fn batch(bench: &Bench, extra: &[&str]) -> Output {
    let dir = tempfile::tempdir().expect("a directory");
    let list = dir.path().join("urls.txt");
    std::fs::write(&list, format!("{ORIGIN_URL}/clean\n{ORIGIN_URL}/look\n")).expect("the list");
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
    let output = batch(&bench, &["--format", "json"]);
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "stderr: {stderr}");
    let entries: serde_json::Value =
        serde_json::from_str(&stdout[stdout.find('[').expect("a JSON array")..]).expect("JSON");
    let entries = entries.as_array().expect("an array");
    assert_eq!(entries.len(), 2, "{stdout}");
    // Both pages were converted: each marker is in its own entry.
    assert!(entries[0].to_string().contains("CLEAN-MARKER"), "{stdout}");
    assert!(entries[1].to_string().contains("LOOK-MARKER"), "{stdout}");
    assert!(
        !stdout.contains("apple.com"),
        "the warning is in the body: {stdout}"
    );
    let lines = warning_lines(&stderr);
    assert_eq!(lines.len(), 1, "one warning expected: {stderr}");
    assert!(lines[0].contains("entry 2"), "wrong label: {}", lines[0]);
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
    let output = batch(&bench, &["--format", "json", "--raw-html"]);
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "stderr: {stderr}");
    assert!(stdout.contains("LOOK-MARKER"), "{stdout}");
    assert!(warning_lines(&stderr).is_empty(), "{stderr}");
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
    assert!(lines[0].contains("source 2"), "wrong label: {}", lines[0]);
    assert!(
        !stderr.contains("xn--pple-43d"),
        "the lookalike host was printed: {stderr}"
    );
}
