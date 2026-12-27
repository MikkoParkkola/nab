// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The rows of the CLI sink table (see the parent module for what they mean).

use super::{Row, Sink};

pub(super) const ROWS: &[Row] = &[
    Row::Screened {
        path: "fetch",
        sink: Sink::Stdout,
        tests: &[
            "tests/cli_fetch.rs::fetch_withholds_an_encoded_instruction_on_every_printed_sink",
            "tests/cli_fetch.rs::fetch_prints_server_header_and_cookie_text_only_after_the_screen",
            "tests/cli_titles.rs::a_redacted_title_is_the_placeholder",
            "tests/fetch_pages.rs::text_aimed_at_the_reader_is_withheld_on_every_page",
        ],
    },
    Row::Screened {
        path: "fetch",
        sink: Sink::Batch,
        tests: &[
            "cmd/fetch_batch.rs::a_title_is_screened",
            "cmd/fetch_batch.rs::an_error_text_is_screened",
            "cmd/fetch_batch.rs::a_skipped_target_is_its_origin",
        ],
    },
    Row::Screened {
        path: "fetch",
        sink: Sink::File,
        tests: &[
            "tests/cli_fetch_persist.rs::a_refused_page_leaves_the_saved_copy_and_a_clean_page_replaces_it",
        ],
    },
    Row::Limit {
        path: "fetch",
        sink: Sink::Persisted,
        reason: "Hebb and the diff snapshot receive text screened first; no test seeds a stored copy and then refuses the new one (only the reading of a refused baseline is tested, in cmd/fetch.rs)",
    },
    Row::Screened {
        path: "browser",
        sink: Sink::Stdout,
        tests: &[
            "cmd/browser.rs::a_page_cannot_smuggle_an_instruction_through_its_final_url_or_title",
        ],
    },
    Row::Limit {
        path: "browser",
        sink: Sink::Body,
        reason: "the rendered body (stdout, JSON or -o) passes the cli_browser guard; testing it needs a live CDP browser",
    },
    Row::Screened {
        path: "spa",
        sink: Sink::Json,
        tests: &[
            "tests/cli_spa.rs::spa_withholds_an_encoded_instruction_in_json_keys_and_values",
            "tests/cli_spa.rs::spa_script_error_line_does_not_carry_the_text_a_page_threw",
            "tests/cli_spa.rs::spa_diagnostics_carry_no_encoded_instruction",
        ],
    },
    Row::Screened {
        path: "stream",
        sink: Sink::Stdout,
        tests: &[
            "cmd/stream.rs::every_printed_field_of_the_stream_info_is_screened",
            "cmd/stream.rs::every_printed_field_of_the_series_listing_is_screened",
            "cmd/stream.rs::the_yle_dl_failure_line_is_screened",
        ],
    },
    Row::Limit {
        path: "stream",
        sink: Sink::Log,
        reason: "the external player is not nab's text (S4); ffmpeg stderr is logged by a library backend",
    },
    Row::Screened {
        path: "analyze",
        sink: Sink::Stdout,
        tests: &["cmd/analyze.rs::the_markdown_and_srt_transcripts_are_screened"],
    },
    Row::Screened {
        path: "analyze",
        sink: Sink::File,
        tests: &["cmd/analyze.rs::a_refused_transcript_leaves_an_existing_file_untouched"],
    },
    Row::Screened {
        path: "submit",
        sink: Sink::Stdout,
        tests: &[
            "tests/cli_submit.rs::submit_withholds_an_encoded_instruction_in_the_response",
            "tests/cli_submit.rs::submit_does_not_print_a_form_action_that_spells_an_instruction",
        ],
    },
    Row::Screened {
        path: "login",
        sink: Sink::Stdout,
        tests: &["tests/cli_login_output.rs::the_page_after_a_login_is_screened"],
    },
    Row::Screened {
        path: "context",
        sink: Sink::Stdout,
        tests: &[
            "tests/cli_context_screen.rs::context_withholds_an_instruction_in_a_source_text_and_title",
        ],
    },
    #[cfg(feature = "task")]
    Row::Screened {
        path: "task",
        sink: Sink::Json,
        tests: &[
            "cmd/screened_apis.rs::an_endpoint_that_spells_an_instruction_is_dropped",
            "cmd/task.rs::an_observation_error_shows_the_origin_of_its_url",
        ],
    },
    Row::Screened {
        path: "watch list",
        sink: Sink::Json,
        tests: &["cmd/watch.rs::the_json_listing_screens_the_servers_validators"],
    },
    Row::NoServerText {
        path: "watch list",
        sink: Sink::Stdout,
        fields: "table of the caller's URLs, ids, intervals and times",
    },
    #[cfg(feature = "impersonate")]
    Row::Screened {
        path: "linkedin export",
        sink: Sink::Stderr,
        tests: &["cmd/linkedin.rs::the_status_line_screens_the_message_the_site_sent"],
    },
    #[cfg(not(feature = "impersonate"))]
    Row::NoServerText {
        path: "linkedin export",
        sink: Sink::Stderr,
        fields: "without the impersonate feature the command prints one fixed message",
    },
    Row::Limit {
        path: "linkedin export",
        sink: Sink::File,
        reason: "the zip is the account owner's own export, saved as received",
    },
    Row::Limit {
        path: "cookies export",
        sink: Sink::Stdout,
        reason: "dumps the local browser jar on request: a credential export, not page text",
    },
    Row::Limit {
        path: "provider install",
        sink: Sink::Stdout,
        reason: "echoes name, version and patterns of a manifest the user chose to install",
    },
    Row::Limit {
        path: "provider list",
        sink: Sink::Stdout,
        reason: "echoes the same manifest fields for providers the user installed",
    },
    Row::NoServerText {
        path: "provider remove",
        sink: Sink::Stdout,
        fields: "the provider name the caller typed",
    },
    Row::NoServerText {
        path: "bench",
        sink: Sink::Stdout,
        fields: "caller's URL, timings; bodies are read and dropped",
    },
    Row::NoServerText {
        path: "fingerprint",
        sink: Sink::Stdout,
        fields: "profiles generated by nab",
    },
    Row::NoServerText {
        path: "auth",
        sink: Sink::Stdout,
        fields: "fields of the user's local 1Password item",
    },
    Row::NoServerText {
        path: "validate",
        sink: Sink::Stdout,
        fields: "fixed labels, timings, byte counts and status numbers for fixed hosts",
    },
    Row::NoServerText {
        path: "doctor",
        sink: Sink::Stdout,
        fields: "checks of local tools and their parsed versions",
    },
    Row::NoServerText {
        path: "otp",
        sink: Sink::Stdout,
        fields: "digits of a local 1Password one-time code plus a fixed label",
    },
    Row::NoServerText {
        path: "annotate",
        sink: Sink::Stderr,
        fields: "caller's file paths and counts; no network access",
    },
    Row::NoServerText {
        path: "rules export",
        sink: Sink::File,
        fields: "rule files embedded in the binary",
    },
    Row::NoServerText {
        path: "rules list",
        sink: Sink::Stdout,
        fields: "embedded rules and the user's own rule files",
    },
    Row::NoServerText {
        path: "watch add",
        sink: Sink::Stdout,
        fields: "URL, selector and interval typed by the caller, plus the new id",
    },
    Row::NoServerText {
        path: "watch remove",
        sink: Sink::Stdout,
        fields: "the id the caller typed",
    },
    Row::NoServerText {
        path: "watch logs",
        sink: Sink::Stdout,
        fields: "ids, times, kinds of change and a snapshot hash prefix",
    },
    Row::NoServerText {
        path: "models fetch",
        sink: Sink::Stdout,
        fields: "constants, sizes, local version, git output of the user's own tools",
    },
    Row::NoServerText {
        path: "models list",
        sink: Sink::Stdout,
        fields: "constants and local file sizes",
    },
    Row::NoServerText {
        path: "models update",
        sink: Sink::Stdout,
        fields: "constants, sizes, git output of the user's own tools",
    },
    Row::NoServerText {
        path: "models verify",
        sink: Sink::Stdout,
        fields: "constants and local file checks",
    },
    Row::NoServerText {
        path: "upgrade",
        sink: Sink::Stdout,
        fields: "local stamp and fixed hints; no network code here",
    },
    Row::NoServerText {
        path: "mcp",
        sink: Sink::Stdout,
        fields: "starts the server, prints nothing itself (the server has its own table)",
    },
    Row::NoServerText {
        path: "mcp serve",
        sink: Sink::Stdout,
        fields: "starts the server, prints nothing itself (the server has its own table)",
    },
    Row::NoServerText {
        path: "mcp install",
        sink: Sink::Stdout,
        fields: "paths of the user's own client config and fixed text",
    },
];
