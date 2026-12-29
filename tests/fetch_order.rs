// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The order `nab fetch` documents for its content sources.
//!
//! What these tests prove, and no more: the `// FETCH-STEP: <name>` comment
//! markers in `src/cmd/fetch.rs` appear in the documented order, and the step
//! table in `docs/fetch-order.md` lists the same names in the same order. They
//! do not run the fetch and do not prove that each marker sits on the code of
//! its step: a marker moved with its code, or code moved away from its marker,
//! is caught only in review. They catch a reordered or renamed marker, and a
//! table edited without the markers.

use std::fs;
use std::path::Path;

/// The documented order, first step first.
const ORDER: [&str; 8] = [
    "render-dom",
    "render",
    "batch",
    "pages",
    "media",
    "site-provider",
    "video-list",
    "generic-fetch",
];

fn read(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn fetch_steps_in_the_code_follow_the_documented_order() {
    let source = read("src/cmd/fetch.rs");
    let steps: Vec<&str> = source
        .lines()
        .filter_map(|line| line.trim().strip_prefix("// FETCH-STEP: "))
        .map(str::trim)
        .collect();
    assert_eq!(steps, ORDER, "FETCH-STEP markers in src/cmd/fetch.rs");
}

#[test]
fn fetch_order_doc_lists_the_same_steps() {
    let doc = read("docs/fetch-order.md");
    let steps: Vec<&str> = doc
        .lines()
        .filter_map(|line| {
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            // `| 1 | step-name | what it does |`; `then`, not `then_some`:
            // a line with no `|` has no third cell to index.
            (cells.len() >= 4 && cells[1].parse::<u8>().is_ok()).then(|| cells[2])
        })
        .collect();
    assert_eq!(steps, ORDER, "step rows in docs/fetch-order.md");
}
