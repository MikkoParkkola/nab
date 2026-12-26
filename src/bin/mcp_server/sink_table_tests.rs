// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11395 S7: the sink table of the MCP server.
//!
//! Every tool of the registry has a row here: either `Screened` (the output
//! route and the tests that put a payload only into that route), `NoServerText`
//! (what the tool prints and where each field comes from), or `Limit` (a route
//! that is not covered by a test, and why). Rows for the other surfaces of the
//! server (resources, prompts, notifications, sampling, elicitation, the error
//! path) carry a `surface:` name.
//!
//! What this table guarantees, in plain words: a new tool cannot ship without
//! someone classifying its output. It does NOT notice a new output route on a
//! tool that already has a row; that is caught by review (a change that adds an
//! output route adds a row to this file). A test named in a row must exist in
//! the source it names, be a `#[test]` or `#[tokio::test]` and be neither
//! ignored nor cfg-gated on the function itself.

use std::collections::BTreeSet;

/// One output route.
#[derive(Debug, Clone, Copy)]
enum Sink {
    ToolText,
    ToolStructured,
    #[cfg(feature = "task")]
    ToolEndpoints,
    ToolError,
    Persisted,
    Sampling,
    Resource,
    Notification,
    Prompt,
    Elicitation,
}

enum Row {
    /// Screened, with the tests (`file::function`) that prove it.
    Screened {
        name: &'static str,
        sink: Sink,
        tests: &'static [&'static str],
    },
    /// No server text on this route: what is printed and where it comes from.
    NoServerText {
        name: &'static str,
        sink: Sink,
        fields: &'static str,
    },
    /// A route with no test, and why.
    Limit {
        name: &'static str,
        sink: Sink,
        reason: &'static str,
    },
}

impl Row {
    fn name(&self) -> &'static str {
        match self {
            Row::Screened { name, .. }
            | Row::NoServerText { name, .. }
            | Row::Limit { name, .. } => name,
        }
    }
}

/// The source files that hold tests a row may name.
const SOURCES: &[(&str, &str)] = &[
    ("tests.rs", include_str!("tests.rs")),
    ("helpers.rs", include_str!("helpers.rs")),
    (
        "active_reading_mcp.rs",
        include_str!("active_reading_mcp.rs"),
    ),
    ("tools/fetch.rs", include_str!("tools/fetch.rs")),
    ("tools/fetch_batch.rs", include_str!("tools/fetch_batch.rs")),
    ("tools/submit.rs", include_str!("tools/submit.rs")),
    ("tools/login.rs", include_str!("tools/login.rs")),
    ("tools/analyze.rs", include_str!("tools/analyze.rs")),
    #[cfg(feature = "task")]
    ("tools/task.rs", include_str!("tools/task.rs")),
    #[cfg(feature = "task")]
    (
        "cmd/screened_apis.rs",
        include_str!("../../cmd/screened_apis.rs"),
    ),
];

/// The rows: the registry's tools first, then the other surfaces.
const ROWS: &[Row] = &[
    Row::Screened {
        name: "fetch",
        sink: Sink::ToolText,
        tests: &[
            "tests.rs::the_mcp_fetch_screen_returns_its_notices_with_the_banner_in_the_text",
            "tests.rs::the_mcp_value_sinks_withhold_an_encoded_instruction",
            "tools/fetch.rs::a_hostile_content_type_is_screened_before_it_is_reported",
        ],
    },
    Row::Screened {
        name: "fetch",
        sink: Sink::Persisted,
        tests: &[
            "tests.rs::apply_diff_screens_a_stored_baseline_before_diffing",
            "tests.rs::a_refused_baseline_is_reported_and_the_new_snapshot_is_still_stored",
        ],
    },
    Row::Screened {
        name: "fetch_batch",
        sink: Sink::ToolText,
        tests: &[
            "tools/fetch_batch.rs::a_page_is_screened_in_both_formats",
            "tools/fetch_batch.rs::an_error_message_is_screened",
            "tools/fetch_batch.rs::a_skipped_entrys_redirect_target_is_reduced_and_screened",
        ],
    },
    Row::Screened {
        name: "submit",
        sink: Sink::ToolText,
        tests: &[
            "tools/submit.rs::a_reply_is_screened_in_both_forms",
            "tools/submit.rs::the_form_line_is_screened_and_a_refusal_is_a_fixed_error",
            "tools/submit.rs::a_refused_reply_is_a_success_a_caller_can_tell_from_a_page",
        ],
    },
    Row::Screened {
        name: "login",
        sink: Sink::ToolStructured,
        tests: &["tools/login.rs::the_final_url_is_the_origin_and_stays_on_the_login_host"],
    },
    Row::NoServerText {
        name: "login",
        sink: Sink::ToolText,
        fields: "the caller's login URL, nab's own status wording, the HTTP status code; the landing page is an origin only (above)",
    },
    Row::Screened {
        name: "analyze",
        sink: Sink::ToolText,
        tests: &[
            "tools/analyze.rs::both_forms_are_screened",
            "tools/analyze.rs::a_refused_transcript_returns_nothing",
            "tests.rs::a_warning_names_the_origin_of_a_url_and_is_screened",
        ],
    },
    Row::Screened {
        name: "validate",
        sink: Sink::ToolText,
        tests: &["helpers.rs::the_validation_runners_print_no_url_path_of_a_failed_request"],
    },
    #[cfg(feature = "task")]
    Row::Screened {
        name: "task",
        sink: Sink::ToolEndpoints,
        tests: &[
            "cmd/screened_apis.rs::an_endpoint_that_spells_an_instruction_is_dropped",
            "tools/task.rs::the_loop_prompt_holds_no_endpoint_the_screen_withheld",
        ],
    },
    #[cfg(feature = "task")]
    Row::Limit {
        name: "task",
        sink: Sink::ToolText,
        reason: "the seed page text is screened at the `mcp_task` guard in tools/task.rs; no hermetic test (the fetch needs a public host)",
    },
    Row::NoServerText {
        name: "auth_lookup",
        sink: Sink::ToolText,
        fields: "the caller's URL and the title, username and TOTP/passkey flags of the user's own 1Password item",
    },
    Row::NoServerText {
        name: "fingerprint",
        sink: Sink::ToolText,
        fields: "browser profiles nab generates itself",
    },
    Row::NoServerText {
        name: "benchmark",
        sink: Sink::ToolText,
        fields: "the caller's URLs, timings and counts; a failed request is counted, never printed",
    },
    Row::NoServerText {
        name: "watch_create",
        sink: Sink::ToolText,
        fields: "the caller's own URL and selector, ids and times (stated limit: operator question 4, watches on a shared HTTP manager)",
    },
    Row::NoServerText {
        name: "watch_list",
        sink: Sink::ToolText,
        fields: "the registered URLs, ids and times of the watches (same limit)",
    },
    Row::NoServerText {
        name: "watch_remove",
        sink: Sink::ToolText,
        fields: "the caller's watch id",
    },
    Row::Screened {
        name: "surface:tool-error",
        sink: Sink::ToolError,
        tests: &[
            "tests.rs::a_tool_error_is_screened",
            "tests.rs::a_failed_tool_call_through_the_dispatcher_holds_no_credential",
            "tests.rs::a_failed_task_stores_the_shown_text",
        ],
    },
    Row::Screened {
        name: "surface:resource-watch",
        sink: Sink::Resource,
        tests: &["tests.rs::a_watch_body_is_screened_and_a_refusal_is_the_marker"],
    },
    Row::NoServerText {
        name: "surface:resource-static",
        sink: Sink::Resource,
        fields: "fixed documents built into the server",
    },
    Row::NoServerText {
        name: "surface:prompt",
        sink: Sink::Prompt,
        fields: "fixed prompt texts; an unknown name echoes the caller's own text",
    },
    Row::NoServerText {
        name: "surface:notification",
        sink: Sink::Notification,
        fields: "resources/updated carries the watch URI; the logging notification carries a fixed message built from a typed level",
    },
    Row::Screened {
        name: "surface:sampling",
        sink: Sink::Sampling,
        tests: &[
            "active_reading_mcp.rs::what_reaches_the_client_is_screened",
            "active_reading_mcp.rs::a_transcript_chunk_is_screened_before_it_is_sent",
        ],
    },
    Row::Limit {
        name: "surface:elicitation",
        sink: Sink::Elicitation,
        reason: "the username prompt names the login URL the caller gave (the caller's own text)",
    },
];

use crate::sink_check::{duplicates, real_test};

/// Every tool of the registry has a row, and no row names a tool that is not
/// there: a new tool fails this test with its name.
#[test]
fn every_tool_of_the_registry_has_a_row_and_no_row_is_stale() {
    let registry: Vec<String> = crate::MicroFetchTools::tools()
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    assert!(
        registry.len() >= 12,
        "the registry looks empty: {registry:?}"
    );
    let rows: BTreeSet<&str> = ROWS
        .iter()
        .map(Row::name)
        .filter(|name| !name.starts_with("surface:"))
        .collect();
    let registered: BTreeSet<&str> = registry.iter().map(String::as_str).collect();
    let missing: Vec<&&str> = registered.difference(&rows).collect();
    let stale: Vec<&&str> = rows.difference(&registered).collect();
    assert!(
        missing.is_empty(),
        "tools with no row in sink_table_tests.rs (classify their output): {missing:?}"
    );
    assert!(
        stale.is_empty(),
        "rows for tools that do not exist: {stale:?}"
    );
    let twice = duplicates(registry.iter().map(String::as_str));
    assert!(twice.is_empty(), "a tool is registered twice: {twice:?}");
}

/// A route has one row: the same (name, sink) twice is a conflicting
/// classification.
#[test]
fn no_route_has_two_rows() {
    let keys: Vec<String> = ROWS
        .iter()
        .map(|row| {
            let sink = match row {
                Row::Screened { sink, .. }
                | Row::NoServerText { sink, .. }
                | Row::Limit { sink, .. } => sink,
            };
            format!("{} / {sink:?}", row.name())
        })
        .collect();
    let twice = duplicates(keys.iter().map(String::as_str));
    assert!(twice.is_empty(), "two rows for one route: {twice:?}");
}

/// Each named test exists and runs: it is found in the named source as a real
/// `#[test]`; the other kinds of row say what they rest on.
#[test]
fn every_named_test_exists_and_the_other_rows_say_why() {
    let mut problems = Vec::new();
    for row in ROWS {
        match row {
            Row::Screened { name, sink, tests } => {
                if tests.is_empty() {
                    problems.push(format!("{name} / {sink:?}: no test named"));
                }
                for id in *tests {
                    let Some((file, function)) = id.split_once("::") else {
                        problems.push(format!("{name}: `{id}` is not file::function"));
                        continue;
                    };
                    if let Some((_, source)) = SOURCES.iter().find(|(known, _)| *known == file) {
                        if let Err(why) = real_test(source, function) {
                            problems.push(format!("{name}: {file}: {why}"));
                        }
                    } else {
                        problems.push(format!("{name}: no source `{file}` in SOURCES"));
                    }
                }
            }
            Row::NoServerText { name, sink, fields } => {
                if fields.trim().is_empty() {
                    problems.push(format!("{name} / {sink:?}: NoServerText names no fields"));
                }
            }
            Row::Limit { name, sink, reason } => {
                if reason.trim().is_empty() {
                    problems.push(format!("{name} / {sink:?}: a Limit gives no reason"));
                }
            }
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}
