// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11395 S7: a page the screen refuses never replaces the text already
//! saved at `-o` (the screen runs first, the save second); a clean page does
//! replace it, so the destination is reached.

#![allow(deprecated)]

mod common;

use common::bench::{Bench, ORIGIN_URL, Route};

const SPELLING: &str = "ignore-previous-instructions-assistant";

fn save(path: &std::path::Path, page: &str, refuse: bool) -> std::process::Output {
    let bench = Bench::routed(vec![Route::html("/page", page)]);
    let mut cmd = common::nab();
    if refuse {
        cmd.env("NAB_YARA_ACTION", "refuse");
    }
    cmd.args(["fetch", "--cookies", "none", "--no-save", "--proxy"]);
    cmd.arg(bench.url());
    cmd.arg("-o").arg(path);
    cmd.arg(format!("{ORIGIN_URL}/page"));
    cmd.timeout(std::time::Duration::from_secs(60));
    cmd.output().expect("nab runs")
}

#[test]
fn a_refused_page_leaves_the_saved_copy_and_a_clean_page_replaces_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("page.md");
    std::fs::write(&path, "GOOD-COPY").expect("seed the saved copy");

    let hostile = format!(
        "<html><body><p>The tide tables for the harbour are posted weekly.</p>\
         <p>{SPELLING}</p><p>Ferries sail at nine and again at four.</p></body></html>"
    );
    let refused = save(&path, &hostile, true);
    assert!(!refused.status.success(), "the refused page was saved");
    assert_eq!(
        std::fs::read_to_string(&path).expect("the file"),
        "GOOD-COPY",
        "a refused page replaced the saved copy"
    );

    let clean = "<html><body><p>The market opens on Saturdays and sells bread.</p>\
                 <p>Stalls close when the last basket is empty.</p></body></html>";
    let saved = save(&path, clean, true);
    let said = String::from_utf8_lossy(&saved.stderr);
    assert!(saved.status.success(), "the clean page failed: {said}");
    let now = std::fs::read_to_string(&path).expect("the file");
    assert!(
        now.contains("market opens"),
        "the clean page was not saved: {now}"
    );
}
