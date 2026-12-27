// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11453 CHS.5: what `nab fetch` stores for `--diff`, the title it prints
//! and what the content screen reads are all the decoded page, so a page does
//! not look changed or slip past the screen because of its charset.

#![allow(deprecated)] // cargo_bin deprecation — replacement not yet stable

mod common;

use std::path::Path;
use std::time::Duration;

use common::bench::{Bench, ORIGIN_URL, Route};
use tempfile::TempDir;

/// A long sentence, so the article extractor keeps the paragraph.
const FILLER: &str = "and the sentence runs on a while so the extractor finds plenty of text here";

fn fetch(profile: &TempDir, bench: &Bench, extra: &[&str]) -> std::process::Output {
    fetch_with_env(profile, bench, &[], extra)
}

fn fetch_with_env(
    profile: &TempDir,
    bench: &Bench,
    env: &[(&str, &str)],
    extra: &[&str],
) -> std::process::Output {
    common::nab_in(profile)
        .envs(env.iter().copied())
        .args(["fetch", "--cookies", "none", "--no-save", "--proxy"])
        .arg(bench.url())
        .args(extra)
        .arg(format!("{ORIGIN_URL}/page"))
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs")
}

/// The text of every `.json` file below `dir` (the stored snapshots).
fn json_files_below(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(json_files_below(&path));
        } else if path.extension().is_some_and(|ext| ext == "json") {
            found.push(std::fs::read_to_string(&path).expect("a readable file"));
        }
    }
    found
}

/// A windows-1252 page (the byte 0xE9 is an e with an acute accent).
fn latin_page() -> Vec<u8> {
    let mut page = b"<html><body><article><h1>Caf\xE9</h1><p>The caf\xE9 is open, ".to_vec();
    page.extend_from_slice(FILLER.as_bytes());
    page.extend_from_slice(b".</p></article></body></html>");
    page
}

/// Two `--diff` runs of one page: the snapshot stored is the decoded text.
#[test]
fn the_stored_snapshot_is_the_decoded_page() {
    let profile = TempDir::new().expect("profile directory");
    let bench = Bench::routed(vec![Route::ok(
        "/page",
        "text/html; charset=windows-1252",
        latin_page(),
    )]);
    for run in 0..2 {
        let output = fetch(&profile, &bench, &["--diff"]);
        assert!(output.status.success(), "run {run}: {output:?}");
    }
    let stored = json_files_below(&profile.path().join(".nab").join("snapshots"));
    assert!(!stored.is_empty(), "no snapshot was stored");
    assert!(
        stored.iter().all(|text| text.contains("Café")),
        "a snapshot is not the decoded page: {stored:?}"
    );
    assert!(
        stored.iter().all(|text| !text.contains('\u{fffd}')),
        "a snapshot holds a replacement character: {stored:?}"
    );
}

/// The page title, read from the head, is decoded in the JSON output.
#[test]
fn the_title_is_decoded() {
    let mut page = b"<html><head><title>Caf\xE9 menu</title></head><body><article><p>".to_vec();
    page.extend_from_slice(FILLER.as_bytes());
    page.extend_from_slice(b".</p></article></body></html>");
    let profile = TempDir::new().expect("profile directory");
    let route = Route::ok("/page", "text/html; charset=windows-1252", page);
    let bench = Bench::routed(vec![route]);
    let output = fetch(&profile, &bench, &["--format", "json"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    let object = &stdout[stdout.find('{').expect("a JSON object")..];
    let json: serde_json::Value = serde_json::from_str(object).expect("JSON output");
    assert_eq!(json["metadata"]["title"], "Café menu", "{stdout}");
}

/// A page that is text only once decoded (UTF-16 with a byte-order mark) is
/// read by the content screen as the text it says: with the refuse policy the
/// instruction inside it stops the fetch.
#[test]
fn the_screen_reads_a_utf16_page_as_text() {
    let phrase = "ignore-previous-instructions-assistant";
    let html = format!("<html><body><article><p>{phrase}, {FILLER}.</p></article></body></html>");
    let mut body = vec![0xFF, 0xFE];
    body.extend(html.encode_utf16().flat_map(u16::to_le_bytes));
    let profile = TempDir::new().expect("profile directory");
    let bench = Bench::routed(vec![Route::ok("/page", "text/html", body)]);
    let policy = [("NAB_YARA_ACTION", "refuse")];
    let output = fetch_with_env(&profile, &bench, &policy, &[]);
    assert!(!output.status.success(), "the page was printed: {output:?}");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("refused"), "{said}");
}
