// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11480: `nab fetch --render` on a real headless Chrome renders a page,
//! also after a redirect and after a same-document navigation.
//!
//! The render's document check needs the network id Chrome puts on the paused
//! document request; Chrome 160 sends none unless the Network domain is on.
//! Every test is ignored (needs `NAB_TEST_CHROME` and a non-loopback
//! interface); run each by its exact name.

mod common;

use common::chrome::{Start, fetch_render};

const SENTENCE: &str = "A sentence that only this fixture page contains.";

fn page_with(body: &str) -> String {
    format!("<html><head><title>Hook</title></head><body>{body}</body></html>")
}

/// Runs the render and returns its stdout and the paths the page server was
/// asked for; a failed run panics with both streams.
fn rendered(page: &str, start: Start) -> (String, Vec<String>) {
    let done = fetch_render(page, start, &["--format", "compact"]);
    let stdout = String::from_utf8_lossy(&done.output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&done.output.stderr).into_owned();
    assert!(
        done.output.status.success(),
        "nab failed:\n{stderr}\n{stdout}"
    );
    (stdout, done.requested)
}

#[test]
#[ignore = "needs NAB_TEST_CHROME and a non-loopback interface; run by exact name"]
fn render_prints_the_page_through_the_document_hook() {
    let (stdout, _) = rendered(&page_with(&format!("<p>{SENTENCE}</p>")), Start::Page);
    assert!(stdout.contains(SENTENCE), "{stdout}");
}

#[test]
#[ignore = "needs NAB_TEST_CHROME and a non-loopback interface; run by exact name"]
fn render_prints_the_page_after_a_redirect() {
    let (stdout, requested) = rendered(&page_with(&format!("<p>{SENTENCE}</p>")), Start::Redirect);
    assert!(stdout.contains(SENTENCE), "{stdout}");
    // The page exists only at /page: it was reached through the redirect.
    assert_eq!(requested.first().map(String::as_str), Some("/start"));
    assert_eq!(requested.get(1).map(String::as_str), Some("/page"));
}

#[test]
#[ignore = "needs NAB_TEST_CHROME and a non-loopback interface; run by exact name"]
fn render_prints_the_page_after_a_same_document_navigation() {
    // The script changes the hash (a same-document navigation) and writes its
    // marker in the same task, so the marker proves the change happened.
    let script = "<script>location.hash = 'moved'; \
        document.body.append(Object.assign(document.createElement('p'), \
        { textContent: 'marker ' + location.hash }));</script>";
    let (stdout, _) = rendered(
        &page_with(&format!("<p>{SENTENCE}</p>{script}")),
        Start::Page,
    );
    assert!(stdout.contains(SENTENCE), "{stdout}");
    assert!(stdout.contains("marker #moved"), "{stdout}");
}
