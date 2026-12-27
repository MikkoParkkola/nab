// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11395 S7: the sink table of the CLI.
//!
//! Every command path of `nab` (walked from clap's own tree, so a new command
//! shows up here by itself) has a row: `Screened` (the output route and the
//! tests that put a payload only into that route), `NoServerText` (what it
//! prints and where each field comes from) or `Limit` (a route with no test,
//! and why).
//!
//! What this table guarantees, in plain words: a new command or subcommand
//! cannot ship without someone classifying its output. It does NOT notice a new
//! output route on a command that already has a row; review catches that (a
//! change that adds an output route adds a row here). A test named in a row
//! must exist in the source it names, be a `#[test]` or `#[tokio::test]`, and
//! be neither ignored nor cfg-gated on the function itself.

#[derive(Debug, Clone, Copy)]
enum Sink {
    Stdout,
    Stderr,
    Json,
    Body,
    Batch,
    File,
    Persisted,
    Log,
}

enum Row {
    Screened {
        path: &'static str,
        sink: Sink,
        tests: &'static [&'static str],
    },
    NoServerText {
        path: &'static str,
        sink: Sink,
        fields: &'static str,
    },
    Limit {
        path: &'static str,
        sink: Sink,
        reason: &'static str,
    },
}

impl Row {
    fn path(&self) -> &'static str {
        match self {
            Row::Screened { path, .. }
            | Row::NoServerText { path, .. }
            | Row::Limit { path, .. } => path,
        }
    }
}

mod checks;
mod rows;

/// The source files that hold the tests a row may name.
const SOURCES: &[(&str, &str)] = &[
    ("tests/cli_fetch.rs", include_str!("../tests/cli_fetch.rs")),
    (
        "tests/fetch_pages.rs",
        include_str!("../tests/fetch_pages.rs"),
    ),
    (
        "tests/cli_titles.rs",
        include_str!("../tests/cli_titles.rs"),
    ),
    ("tests/cli_spa.rs", include_str!("../tests/cli_spa.rs")),
    (
        "tests/cli_fetch_persist.rs",
        include_str!("../tests/cli_fetch_persist.rs"),
    ),
    (
        "tests/cli_submit.rs",
        include_str!("../tests/cli_submit.rs"),
    ),
    (
        "tests/cli_login_output.rs",
        include_str!("../tests/cli_login_output.rs"),
    ),
    (
        "tests/cli_context_screen.rs",
        include_str!("../tests/cli_context_screen.rs"),
    ),
    ("cmd/fetch_batch.rs", include_str!("cmd/fetch_batch.rs")),
    ("cmd/browser.rs", include_str!("cmd/browser.rs")),
    ("cmd/stream.rs", include_str!("cmd/stream.rs")),
    ("cmd/analyze.rs", include_str!("cmd/analyze.rs")),
    ("cmd/task.rs", include_str!("cmd/task.rs")),
    ("cmd/watch.rs", include_str!("cmd/watch.rs")),
    ("cmd/linkedin.rs", include_str!("cmd/linkedin.rs")),
    #[cfg(feature = "task")]
    ("cmd/screened_apis.rs", include_str!("cmd/screened_apis.rs")),
];
