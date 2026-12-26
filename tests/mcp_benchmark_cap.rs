// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11469: the MCP `benchmark` tool reads each answer under the 10 MiB size
//! cap, as `fetch` does, times the sample to the cap, and reports how many
//! samples were cut (`cut` in each result, and a sentence in the text). The
//! pages come from the hermetic bench proxy at a logical public origin.

mod common;

use common::bench::{Bench, ORIGIN_HOST, Route};
use common::call_mcp_tool;

const CAP: usize = 10 * 1024 * 1024;

/// Calls the `benchmark` tool on `/page` with one iteration; returns the text
/// of the answer and the first entry of its structured results.
fn benchmark(page: Vec<u8>) -> (String, serde_json::Value) {
    let bench = Bench::routed(vec![Route::ok("/page", "text/html", page)]);
    let arguments =
        serde_json::json!({ "urls": format!("http://{ORIGIN_HOST}/page"), "iterations": 1 });
    let result = call_mcp_tool(&bench, "benchmark", &arguments);
    assert_ne!(result["isError"], true, "{result}");
    let text = result["content"]
        .as_array()
        .expect("content items")
        .iter()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let first = result["structuredContent"]["results"][0].clone();
    (text, first)
}

/// A page over the cap still times, and the result says its one sample was cut.
#[test]
fn a_page_over_the_cap_is_timed_to_the_cap_and_reported_cut() {
    let (text, entry) = benchmark(vec![b' '; CAP + 1]);
    assert_eq!(entry["iterations"], 1, "{entry}");
    assert_eq!(entry["errors"], 0, "{entry}");
    assert_eq!(entry["cut"], 1, "{entry}");
    assert!(
        text.contains(&format!("Cut at the {CAP}-byte cap: 1 of 1 iterations")),
        "the cut sample is not named: {text}"
    );
}

/// A page under the cap has `cut` 0 and no sentence (the control).
#[test]
fn a_page_under_the_cap_is_not_reported_cut() {
    let (text, entry) = benchmark(b"<html><body>small</body></html>".to_vec());
    assert_eq!(entry["iterations"], 1, "{entry}");
    assert_eq!(entry["cut"], 0, "{entry}");
    assert!(!text.contains("Cut at"), "a cut was reported: {text}");
}
