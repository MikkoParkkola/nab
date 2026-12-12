// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! The order `nab fetch` tries its content sources in is one fixed sequence:
//! the `// FETCH-STEP: <name>` markers in `src/cmd/fetch.rs` and the table in
//! `docs/fetch-order.md` both list it, and this test pins both to it. Moving a
//! step in the code, or editing the table without the code, fails here.

use std::fs;
use std::path::Path;

/// The documented order, first step first.
const ORDER: [&str; 6] = [
    "render-dom",
    "render",
    "batch",
    "media",
    "site-provider",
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
