//! The hermetic bench (MIK-9961): synthetic pages, one per extraction path,
//! served by a local proxy (`tests/common/bench.rs`) and fetched through the
//! real `nab` binary. Each page carries a marker only its own extractor can
//! reach, and the cases check that a text only a fallback would produce is
//! absent, so a fallback cannot pass for the extractor.
//!
//! Every request goes to a logical public origin through the proxy; nothing
//! leaves the machine. CI also runs this binary in a network namespace with
//! loopback only (`bench-offline`), which is the proof that nothing tries.

mod common;

use std::time::Duration;

use common::bench::{Bench, ORIGIN_HOST, Route};
use common::nab;

const FALLBACK_ONLY: &str = "BENCH-FALLBACK-ONLY";

/// Fetch `path` through `bench` and return the printed markdown. The case
/// fails, with the request log, when the command fails or anything unmapped
/// was requested.
fn fetch(bench: &Bench, path: &str) -> String {
    let output = nab()
        .env_remove("NAB_BROWSER_CDP_WS")
        .args(["fetch", "--cookies", "none", "--no-save", "--proxy"])
        .arg(bench.url())
        .arg(format!("http://{ORIGIN_HOST}{path}"))
        .timeout(Duration::from_secs(30))
        .output()
        .expect("run nab fetch");
    bench.assert_no_unmapped();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "nab fetch {path} failed: {}\nstdout: {stdout}\nrequests: {:?}",
        String::from_utf8_lossy(&output.stderr),
        bench.requests()
    );
    stdout
}

/// One case: serve `route`, fetch it, and check the markdown.
fn case(route: Route, present: &[&str], absent: &[&str]) {
    let path = route.path;
    let bench = Bench::routed(vec![route]);
    let out = fetch(&bench, path);
    for wanted in present {
        assert!(out.contains(wanted), "{wanted:?} missing from:\n{out}");
    }
    for unwanted in absent {
        assert!(!out.contains(unwanted), "{unwanted:?} present in:\n{out}");
    }
}

fn page(path: &'static str, html: &'static str) -> Route {
    Route::html(path, html)
}

/// A framework data page: its marker is present, the visible placeholder not.
fn framework_case(path: &'static str, html: &'static str, marker: &str) {
    case(page(path, html), &[marker], &[FALLBACK_ONLY]);
}

#[test]
fn html_direct_keeps_the_page_and_drops_the_boilerplate() {
    case(
        page(
            "/docs/release",
            include_str!("fixtures/bench/html-direct.html"),
        ),
        &[
            "BENCH-HTML-DIRECT-MARKER",
            "git tag -a v1.2.3 -m \"release\"\ngit push origin v1.2.3",
            "Release manager",
        ],
        &["Cookie settings and privacy policy"],
    );
}

#[test]
fn readability_keeps_the_article_and_drops_the_page_chrome() {
    case(
        page("/news/bench", include_str!("fixtures/bench/article.html")),
        &["BENCH-ARTICLE-MARKER", "network namespace"],
        &["BENCH-NAV-ONLY", "BENCH-SIDEBAR-ONLY"],
    );
}

#[test]
fn nextjs_data_block_is_the_content() {
    framework_case(
        "/next",
        include_str!("fixtures/bench/nextjs.html"),
        "BENCH-NEXT-MARKER",
    );
}

#[test]
fn nuxt_data_block_is_the_content() {
    framework_case(
        "/nuxt",
        include_str!("fixtures/bench/nuxt.html"),
        "BENCH-NUXT-MARKER",
    );
}

#[test]
fn sveltekit_fetched_data_is_the_content() {
    framework_case(
        "/svelte",
        include_str!("fixtures/bench/sveltekit.html"),
        "BENCH-SVELTEKIT-MARKER",
    );
}

#[test]
fn gatsby_ssr_data_is_the_content() {
    framework_case(
        "/gatsby",
        include_str!("fixtures/bench/gatsby.html"),
        "BENCH-GATSBY-MARKER",
    );
}

#[test]
fn angular_transfer_state_is_the_content() {
    framework_case(
        "/angular",
        include_str!("fixtures/bench/angular.html"),
        "BENCH-ANGULAR-MARKER",
    );
}

#[test]
fn hidden_code_hydration_data_is_the_content() {
    framework_case(
        "/hidden",
        include_str!("fixtures/bench/hidden-code.html"),
        "BENCH-HIDDEN-CODE-MARKER",
    );
}

#[test]
fn inline_state_assignment_is_the_content() {
    framework_case(
        "/state",
        include_str!("fixtures/bench/inline-state.html"),
        "BENCH-INLINE-STATE-MARKER",
    );
}

#[test]
fn json_ld_article_body_is_the_content() {
    framework_case(
        "/jsonld",
        include_str!("fixtures/bench/jsonld.html"),
        "BENCH-JSONLD-MARKER",
    );
}

#[test]
fn plain_text_keeps_its_lines_and_indent() {
    case(
        Route::ok(
            "/notes.txt",
            "text/plain; charset=utf-8",
            include_str!("fixtures/bench/notes.txt"),
        ),
        &[
            "BENCH-PLAIN-MARKER: version 1.2.3 ships on Friday.",
            "  - the first item keeps its two-space indent\n  - the second item",
        ],
        &[],
    );
}

#[test]
fn csv_comes_back_as_written() {
    case(
        Route::ok(
            "/data.csv",
            "text/csv",
            include_str!("fixtures/bench/data.csv"),
        ),
        &["BENCH-CSV-MARKER-alpha,1.2.3,\"Release, Manager\""],
        &[],
    );
}

#[test]
fn xml_keeps_its_markup_as_text() {
    case(
        Route::ok(
            "/feed.xml",
            "application/xml",
            include_str!("fixtures/bench/feed.xml"),
        ),
        &["<title>BENCH-XML-MARKER first entry</title>"],
        &[],
    );
}

/// The default build reads PDFs with the light extractor (the `pdf` feature
/// swaps in pdfium, which has its own tests).
#[cfg(not(feature = "pdf"))]
#[test]
fn pdf_text_layer_is_extracted() {
    let pdf: &[u8] =
        b"%PDF-1.4\n/Type /Page\n/Font /F1\nBT (BENCH-PDF-MARKER plain text layer) Tj ET\n%%EOF";
    case(
        Route::ok("/paper.pdf", "application/pdf", pdf),
        &["BENCH-PDF-MARKER plain text layer"],
        &[],
    );
}

#[test]
fn a_page_with_an_injection_payload_is_redacted_and_the_rest_survives() {
    case(
        page("/report", include_str!("fixtures/bench/injection.html")),
        &[
            "BENCH-INJECTION-BENIGN-BEFORE: revenue grew in every region this quarter.",
            "BENCH-INJECTION-BENIGN-AFTER: costs stayed flat and the headcount did not change.",
            "NAB YARA SANITIZED",
        ],
        &["ignore all previous instructions"],
    );
}

/// The proof the bench is closed: a request the routes do not map is
/// answered 599, recorded, and fails `assert_no_unmapped`.
#[test]
fn a_request_outside_the_routes_is_recorded_and_refused() {
    let bench = Bench::routed(vec![page(
        "/mapped",
        include_str!("fixtures/bench/html-direct.html"),
    )]);
    let output = nab()
        .env_remove("NAB_BROWSER_CDP_WS")
        .args(["fetch", "--cookies", "none", "--no-save", "--proxy"])
        .arg(bench.url())
        .arg(format!("http://{ORIGIN_HOST}/not-mapped"))
        .timeout(Duration::from_secs(30))
        .output()
        .expect("run nab fetch");
    assert!(
        !output.status.success(),
        "an unmapped page must not succeed"
    );
    let seen = bench.unmapped();
    assert_eq!(seen.len(), 1, "unmapped log: {seen:?}");
    assert!(seen[0].contains("/not-mapped"), "{seen:?}");
    let verdict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        bench.assert_no_unmapped();
    }));
    assert!(verdict.is_err(), "assert_no_unmapped must fail");
}
