// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11434: `nab fetch --diff` with a token budget stores and compares the
//! whole page; the budget only limits what is printed.
//!
//! The ticket's fail-fast reproduction, through the real binary: a long page
//! fetched twice with a small `--max-output-tokens`, changing only its last
//! paragraph between the two fetches.

#![cfg(unix)]

mod common;

use std::fmt::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::bench::{Bench, http_bytes_response};
use tempfile::TempDir;

const TAIL_OLD: &str = "closing remark first edition";
const TAIL_NEW: &str = "closing remark second edition";

fn page(tail: &str, filler: &str) -> String {
    let mut html = String::from("<html><head><title>Long page</title></head><body>");
    // Text outside the article: whole-page extraction keeps it, readability
    // extraction may not, so a budget-dependent extraction would show here.
    html.push_str("<aside><p>Related links and side notes that are not part of the article.</p>");
    html.push_str("<p>Subscribe to the newsletter and read the other posts as well.</p></aside>");
    html.push_str("<article><h1>Long page</h1>");
    for i in 0..60 {
        let _ = write!(html, "<p>Paragraph {i}: {}</p>", filler.repeat(6));
    }
    let _ = write!(html, "<p>{tail}</p></article></body></html>");
    html
}

const FILLER: &str = "steady unchanging filler words repeat here. ";
const FILLER_NEW: &str = "every single paragraph was rewritten today. ";

/// A proxy that serves the same page every time.
fn steady_bench() -> Bench {
    Bench::with_handler(Arc::new(|_request: &str| {
        http_bytes_response(
            "200 OK",
            Some("text/html; charset=utf-8"),
            page(TAIL_OLD, FILLER).as_bytes(),
        )
    }))
}

/// A proxy that serves the old page on the first request and the new one
/// after. `second_filler` is the body text of the second page's paragraphs.
fn bench(second_filler: &'static str) -> Bench {
    let served = Arc::new(AtomicUsize::new(0));
    Bench::with_handler(Arc::new(move |_request: &str| {
        let body = if served.fetch_add(1, Ordering::SeqCst) == 0 {
            page(TAIL_OLD, FILLER)
        } else {
            page(TAIL_NEW, second_filler)
        };
        http_bytes_response("200 OK", Some("text/html; charset=utf-8"), body.as_bytes())
    }))
}

fn fetch_with_diff(
    profile: &TempDir,
    proxy: &str,
    format: &str,
    budget: &str,
) -> std::process::Output {
    fetch_with(
        profile,
        proxy,
        &["--format", format, "--max-output-tokens", budget],
    )
}

/// `nab fetch --diff` of the test page through `proxy`, with `options` added.
fn fetch_with(profile: &TempDir, proxy: &str, options: &[&str]) -> std::process::Output {
    common::nab_in(profile)
        .args(["fetch", "--cookies", "none", "--no-save", "--diff"])
        .args(options)
        .args(["--proxy", proxy, "http://93.184.216.34/long"])
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .expect("run nab fetch")
}

/// Every snapshot file under `dir`, read as text.
fn snapshot_texts(dir: &Path) -> Vec<String> {
    let mut texts = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return texts;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            texts.extend(snapshot_texts(&path));
        } else if path.extension().is_some_and(|ext| ext == "json") {
            texts.push(std::fs::read_to_string(&path).expect("read a snapshot"));
        }
    }
    texts
}

/// The budget of the reproduction: 100 tokens, 80 after the output headroom,
/// about 320 bytes of a 17,000-byte page. It cannot hold the diff's context
/// paragraph and the change together, only the change.
const BUDGET: &str = "100";

/// MIK-11434.DIFF.1: a change outside the first budget's worth of text is
/// reported, and the saved snapshot is the whole page. The budget keeps the
/// change, not the context around it, and says so.
#[test]
fn a_change_outside_the_budget_is_reported_and_the_whole_page_is_stored() {
    let profile = TempDir::new().expect("profile directory");
    let bench = bench(FILLER);

    let first = fetch_with_diff(&profile, &bench.url(), "full", BUDGET);
    assert!(first.status.success(), "{first:?}");
    let second = fetch_with_diff(&profile, &bench.url(), "full", BUDGET);
    assert!(second.status.success(), "{second:?}");

    let out = String::from_utf8_lossy(&second.stdout);
    assert!(
        out.contains(TAIL_NEW),
        "the changed last paragraph is not in the diff:\n{out}"
    );
    assert!(
        !out.contains("Paragraph 59"),
        "the context line was kept over the change:\n{out}"
    );
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert_eq!(
        stderr
            .matches("[diff context left out to fit the budget]")
            .count(),
        1,
        "{stderr}"
    );
    assert!(!stderr.contains("[truncated: diff:"), "{stderr}");

    let stored = snapshot_texts(&profile.path().join(".nab").join("snapshots"));
    // Snapshot files are named by the second, so two quick runs may share one.
    assert!(!stored.is_empty(), "no snapshot was stored");
    assert!(
        stored.iter().all(|text| text.contains("Paragraph 59")),
        "a stored snapshot is a cut excerpt, not the whole page"
    );
    assert!(
        stored.iter().any(|text| text.contains(TAIL_NEW)),
        "the new tail was never stored"
    );
}

/// MIK-11434.DIFF.1: the diff is output like any other, so the budget cuts it
/// and says so once on stderr. With `--format json` stdout stays valid JSON.
#[test]
fn a_large_diff_is_cut_to_the_budget_and_says_so() {
    for format in ["full", "json"] {
        let profile = TempDir::new().expect("profile directory");
        let bench = bench(FILLER_NEW);

        let first = fetch_with_diff(&profile, &bench.url(), format, BUDGET);
        assert!(first.status.success(), "{format}: {first:?}");
        let second = fetch_with_diff(&profile, &bench.url(), format, BUDGET);
        assert!(second.status.success(), "{format}: {second:?}");

        let stderr = String::from_utf8_lossy(&second.stderr);
        assert_eq!(
            stderr.matches("[truncated: diff:").count(),
            1,
            "{format}: the diff cut is reported once:\n{stderr}"
        );
        assert!(
            !stderr.contains("context left out"),
            "{format}: dropping context cannot make this diff fit:\n{stderr}"
        );
        // 80 tokens, four bytes each: in Full the diff and the page excerpt
        // share that on stdout; with JSON the diff is on stderr and has it to
        // itself. The diff is about 40,000 bytes uncut.
        let shown = if format == "json" {
            String::from_utf8_lossy(&second.stderr).into_owned()
        } else {
            String::from_utf8_lossy(&second.stdout).into_owned()
        };
        assert!(
            shown.len() < 6_000,
            "{format}: the diff was not cut ({} bytes)",
            shown.len()
        );
        if format == "json" {
            serde_json::from_slice::<serde_json::Value>(&second.stdout)
                .expect("stdout stays valid JSON");
        }
    }
}

/// MIK-11434.DIFF.1: a budget too small even for the change alone cuts the
/// diff and says so; it does not claim to have left only the context out.
#[test]
fn a_budget_too_small_for_the_change_reports_the_cut() {
    let profile = TempDir::new().expect("profile directory");
    let bench = bench(FILLER);

    let first = fetch_with_diff(&profile, &bench.url(), "full", "20");
    assert!(first.status.success(), "{first:?}");
    let second = fetch_with_diff(&profile, &bench.url(), "full", "20");
    assert!(second.status.success(), "{second:?}");

    let stderr = String::from_utf8_lossy(&second.stderr);
    assert_eq!(stderr.matches("[truncated: diff:").count(), 1, "{stderr}");
    assert!(!stderr.contains("context left out"), "{stderr}");
}

/// The text a stored snapshot holds, from its JSON.
fn snapshot_page(json: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(json).expect("snapshot JSON");
    value["text"].as_str().expect("snapshot text").to_owned()
}

/// A short article between two large blocks of page chrome. Whole-page
/// extraction keeps the chrome; the article extractor, which a budget makes the
/// converter prefer, does not. A page that is mostly article would come out the
/// same either way and prove nothing.
fn chrome_page() -> String {
    let chrome = "Navigation Subscribe Comments Related ".repeat(200);
    let article = "This article body is the useful content of the page. ".repeat(8);
    format!(
        "<html><body><nav>{chrome}</nav><main><article><h1>Budgeted Article</h1>\
         <p>{article}</p></article></main><footer>{chrome}</footer></body></html>"
    )
}

/// A proxy that serves [`chrome_page`] every time.
fn chrome_bench() -> Bench {
    Bench::with_handler(Arc::new(|_request: &str| {
        http_bytes_response(
            "200 OK",
            Some("text/html; charset=utf-8"),
            chrome_page().as_bytes(),
        )
    }))
}

/// MIK-11434: the page a diff stores is the same whatever the budget, so
/// changing the budget between two runs is no change in the page.
#[test]
fn the_stored_page_does_not_depend_on_the_budget() {
    let mut pages = Vec::new();
    for options in [
        vec![],
        vec!["--max-output-tokens", "100"],
        vec!["--max-output-tokens", "300"],
    ] {
        let profile = TempDir::new().expect("profile directory");
        let bench = chrome_bench();
        let run = fetch_with(&profile, &bench.url(), &options);
        assert!(run.status.success(), "{options:?}: {run:?}");
        let stored = snapshot_texts(&profile.path().join(".nab").join("snapshots"));
        assert_eq!(stored.len(), 1, "{options:?}");
        pages.push(snapshot_page(&stored[0]));
    }
    // The fixture must tell the two extractions apart, or this proves nothing.
    assert!(
        pages[0].contains("Navigation Subscribe"),
        "the fixture no longer makes whole-page extraction keep the chrome"
    );
    assert_eq!(pages[0], pages[1], "budget 100 stored another page");
    assert_eq!(pages[0], pages[2], "budget 300 stored another page");

    let profile = TempDir::new().expect("profile directory");
    let bench = chrome_bench();
    let first = fetch_with(&profile, &bench.url(), &["--max-output-tokens", "100"]);
    assert!(first.status.success(), "{first:?}");
    let second = fetch_with(&profile, &bench.url(), &["--max-output-tokens", "300"]);
    assert!(second.status.success(), "{second:?}");
    let out = String::from_utf8_lossy(&second.stdout);
    assert!(out.contains("No changes detected"), "{out}");
}

/// MIK-11434: `--focus` and a budget shape what is printed, never what is
/// stored: the snapshot holds the whole unfocused page.
#[test]
fn focus_and_a_budget_do_not_change_the_stored_page() {
    let profile = TempDir::new().expect("profile directory");
    let bench = steady_bench();
    let run = fetch_with(
        &profile,
        &bench.url(),
        &["--focus", "closing remark", "--max-output-tokens", "100"],
    );
    assert!(run.status.success(), "{run:?}");
    let stored = snapshot_texts(&profile.path().join(".nab").join("snapshots"));
    assert_eq!(stored.len(), 1);
    let page = snapshot_page(&stored[0]);
    assert!(page.contains("Paragraph 0:"), "the first paragraph is gone");
    assert!(page.contains("Paragraph 59:"), "a middle paragraph is gone");
    assert!(page.contains(TAIL_OLD), "the tail is gone");
}

/// The number after `marker` in `stderr`, as the cut lines print it.
fn tokens_after(stderr: &str, marker: &str) -> Option<usize> {
    let start = stderr.find(marker)? + marker.len();
    stderr[start..].split_whitespace().next()?.parse().ok()
}

/// MIK-11434.TOTAL.1: with `--diff` and a budget, what reaches stdout stays
/// within the budget as a whole. 400 tokens are 320 after the output headroom.
/// A first fetch prints a page excerpt only; the second prints a diff and an
/// excerpt, and may not print more than the first did.
#[test]
fn the_diff_and_the_page_excerpt_share_one_budget() {
    for format in ["full", "compact"] {
        let profile = TempDir::new().expect("profile directory");
        let bench = bench(FILLER_NEW);

        let first = fetch_with_diff(&profile, &bench.url(), format, "400");
        assert!(first.status.success(), "{format}: {first:?}");
        let second = fetch_with_diff(&profile, &bench.url(), format, "400");
        assert!(second.status.success(), "{format}: {second:?}");

        // What is written: the second run may exceed the first by timing
        // digits, not by a second budget's worth of text (1,200 bytes or more).
        assert!(
            second.stdout.len() <= first.stdout.len() + 100,
            "{format}: stdout grew from {} to {} bytes",
            first.stdout.len(),
            second.stdout.len()
        );
        // The program's own counts agree.
        let stderr = String::from_utf8_lossy(&second.stderr);
        let page = tokens_after(&stderr, "[truncated: shown ").expect("the page cut line");
        let diff = tokens_after(&stderr, "[truncated: diff: shown ").expect("the diff cut line");
        assert!(page + diff <= 320, "{format}: {page} + {diff} tokens");
    }
}

/// MIK-11434.TOTAL.1: a small change leaves the excerpt what the diff did not
/// use, and says nothing about a cut diff.
#[test]
fn a_small_diff_leaves_the_page_excerpt_its_remainder() {
    for format in ["full", "compact"] {
        let profile = TempDir::new().expect("profile directory");
        let bench = bench(FILLER);

        let first = fetch_with_diff(&profile, &bench.url(), format, "400");
        assert!(first.status.success(), "{format}: {first:?}");
        let second = fetch_with_diff(&profile, &bench.url(), format, "400");
        assert!(second.status.success(), "{format}: {second:?}");

        let stderr = String::from_utf8_lossy(&second.stderr);
        assert!(!stderr.contains("[truncated: diff:"), "{format}: {stderr}");
        let page = tokens_after(&stderr, "[truncated: shown ").expect("the page cut line");
        assert!(
            (100..=280).contains(&page),
            "{format}: the excerpt shows {page} tokens"
        );
    }
}

/// MIK-11434.TOTAL.1: with `--format json` the diff goes to stderr, so the
/// excerpt keeps its whole allowance.
#[test]
fn with_json_the_page_excerpt_keeps_the_whole_budget() {
    let profile = TempDir::new().expect("profile directory");
    let bench = bench(FILLER_NEW);

    let first = fetch_with_diff(&profile, &bench.url(), "json", "400");
    assert!(first.status.success(), "{first:?}");
    let second = fetch_with_diff(&profile, &bench.url(), "json", "400");
    assert!(second.status.success(), "{second:?}");

    let stderr = String::from_utf8_lossy(&second.stderr);
    let page = tokens_after(&stderr, "[truncated: shown ").expect("the page cut line");
    assert!(page >= 290, "the excerpt shows {page} tokens");
}

/// MIK-11434.TOTAL.1: a first fetch has no diff, but Full prints one line
/// saying there is no baseline, and that line takes its share of the budget.
#[test]
fn the_first_fetch_line_in_full_comes_off_the_excerpt() {
    let mut shown = Vec::new();
    for format in ["full", "compact"] {
        let profile = TempDir::new().expect("profile directory");
        let bench = bench(FILLER);
        let first = fetch_with_diff(&profile, &bench.url(), format, "400");
        assert!(first.status.success(), "{format}: {first:?}");
        let stderr = String::from_utf8_lossy(&first.stderr);
        shown.push(tokens_after(&stderr, "[truncated: shown ").expect("the page cut line"));
    }
    assert!(
        shown[0] + 8 <= shown[1],
        "full shows {} tokens, compact {}: the line took nothing",
        shown[0],
        shown[1]
    );
}

/// MIK-11440: `--diff` with `--batch` compares nothing, so it is refused
/// before any request. The same batch without `--diff` does reach the fixture.
#[test]
fn a_diff_with_a_batch_is_refused_before_any_request() {
    let profile = TempDir::new().expect("profile directory");
    let bench = steady_bench();
    let list = profile.path().join("urls.txt");
    std::fs::write(&list, "http://93.184.216.34/long\n").expect("write the list");
    let list = list.to_str().expect("a utf-8 path").to_owned();
    let batch = |extra: &[&str]| {
        common::nab_in(&profile)
            .args([
                "fetch",
                "--cookies",
                "none",
                "--no-save",
                "--proxy",
                &bench.url(),
            ])
            .args(extra)
            .args(["--batch", &list])
            .timeout(std::time::Duration::from_secs(120))
            .output()
            .expect("run nab fetch")
    };

    let control = batch(&[]);
    assert!(control.status.success(), "{control:?}");
    // A batch asks for robots.txt before the page, so count the page alone.
    let page_requests = |bench: &Bench| {
        bench
            .requests()
            .iter()
            .filter(|line| !line.contains("/robots.txt"))
            .count()
    };
    assert_eq!(
        page_requests(&bench),
        1,
        "the control did not reach the fixture"
    );
    let seen = bench.requests().len();

    let refused = batch(&["--diff"]);
    assert!(!refused.status.success(), "{refused:?}");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("--diff compares a page's text"), "{stderr}");
    assert_eq!(bench.requests().len(), seen, "a request was made");
}

/// MIK-11440: `--diff` with a byte-for-byte `-o` file is refused before any
/// request, and the file is not written.
#[test]
fn a_diff_with_a_byte_for_byte_file_is_refused_before_any_request() {
    let profile = TempDir::new().expect("profile directory");
    let bench = steady_bench();
    let destination = profile.path().join("logo.png");

    let refused = common::nab_in(&profile)
        .args([
            "fetch",
            "--cookies",
            "none",
            "--no-save",
            "--diff",
            "--proxy",
            &bench.url(),
        ])
        .arg("-o")
        .arg(&destination)
        .arg("http://93.184.216.34/long")
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .expect("run nab fetch");

    assert!(!refused.status.success(), "{refused:?}");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("--diff compares a page's text"), "{stderr}");
    assert!(!destination.exists(), "the file was written");
    assert!(bench.requests().is_empty(), "a request was made");
}
