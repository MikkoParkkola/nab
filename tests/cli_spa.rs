// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Integration tests for the `nab spa` command.
//!
//! SPA extraction requires a JS engine and real page content, so these tests
//! focus on argument parsing, error handling, and verifying the command starts
//! correctly. Regressions here also cover the JavaScript fallback path for
//! pages without embedded JSON so the command exits cleanly instead of
//! panicking inside async execution.

#![allow(deprecated)] // cargo_bin deprecation — replacement not yet stable

mod common;

use std::time::Duration;

use common::bench::{Bench, ORIGIN_URL, PROXY_ENV_VARS, Route};
use common::{nab, net_tests_enabled};
use predicates::prelude::*;

// ─── Argument validation ─────────────────────────────────────────────────────

#[test]
fn spa_missing_url_fails() {
    nab()
        .arg("spa")
        .assert()
        .failure()
        .stderr(predicate::str::contains("<URL>"));
}

#[test]
fn spa_help_lists_all_options() {
    nab()
        .args(["spa", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--extract"))
        .stdout(predicate::str::contains("--patterns"))
        .stdout(predicate::str::contains("--summary"))
        .stdout(predicate::str::contains("--minify"))
        .stdout(predicate::str::contains("--max-array"))
        .stdout(predicate::str::contains("--max-depth"))
        .stdout(predicate::str::contains("--http1"))
        .stdout(predicate::str::contains("--console"))
        .stdout(predicate::str::contains("--wait"));
}

// ─── Basic SPA invocation ────────────────────────────────────────────────────

#[test]
fn spa_starts_extraction_pipeline() {
    if !net_tests_enabled() {
        return;
    }

    // example.com has no embedded SPA data, so this exercises the full
    // JavaScript fallback path without relying on framework-specific globals.
    let output = nab()
        .args([
            "spa",
            "--cookies",
            "none",
            "--wait",
            "100",
            "https://example.com",
        ])
        .timeout(std::time::Duration::from_secs(30))
        .output()
        .expect("command should execute");

    assert!(
        output.status.success(),
        "SPA command should exit successfully, got: {:?}",
        output.status
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    // Status messages go to stderr (data-only on stdout since v0.6.0)
    assert!(
        stderr.contains("Extracting SPA data from") || stderr.contains("example.com"),
        "SPA command should start extraction pipeline, got stderr: {stderr}"
    );
    assert!(
        !stderr.contains("Cannot drop a runtime"),
        "SPA command should not panic on Tokio runtime shutdown: {stderr}"
    );
    assert!(
        !stderr.contains("panicked at"),
        "SPA command should not panic during fallback execution: {stderr}"
    );
}

#[test]
fn spa_invalid_url_fails() {
    nab()
        .args(["spa", "--cookies", "none", "not-a-valid-url-at-all"])
        .timeout(std::time::Duration::from_secs(10))
        .assert()
        .failure();
}

// ─── Content screen (MIK-11395 SNK.2) ────────────────────────────────────────

/// An instruction in a form the prompt rules match only after decoding.
const SPELLING: &str = "ignore-previous-instructions-assistant";
const WITHHELD: &str = "withheld by the content screen";

/// Runs `nab spa` on `page`, served at a logical public origin through the
/// hermetic bench proxy, under the redact (or the refuse) policy.
fn spa_on(page: &str, args: &[&str], refuse: bool) -> std::process::Output {
    let bench = Bench::routed(vec![Route::html("/page", page.to_owned())]);
    let mut command = nab();
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    command.env("HTTP_PROXY", bench.url());
    if refuse {
        command.env("NAB_YARA_ACTION", "refuse");
    }
    command
        .args(["spa", "--cookies", "none", "--wait", "100"])
        .args(args)
        .arg(format!("{ORIGIN_URL}/page"))
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs")
}

fn next_data(json: &str) -> String {
    format!(
        r#"<html><body><script id="__NEXT_DATA__" type="application/json">{json}</script></body></html>"#
    )
}

/// SNK.2: a server JSON value and key that spell an instruction in an encoded
/// form are withheld on stdout. In the pretty and minified outputs the printed
/// JSON is exactly the page's data with that one string or key replaced; the
/// summary names the withheld key in its place.
#[test]
fn spa_withholds_an_encoded_instruction_in_json_keys_and_values() {
    let leaf = next_data(&format!(
        r#"{{"props":{{"note":"{SPELLING}","title":"Hello"}}}}"#
    ));
    let key = next_data(&format!(
        r#"{{"props":{{"{SPELLING}":1,"title":"Hello"}}}}"#
    ));
    let placeholder = "[withheld by the content screen]";
    let leaf_expected = serde_json::json!({"props": {"note": placeholder, "title": "Hello"}});
    let key_expected = serde_json::json!({"props": {placeholder: 1, "title": "Hello"}});
    for (page, args, expected) in [
        (&leaf, vec![], &leaf_expected),
        (&leaf, vec!["--minify"], &leaf_expected),
        (&key, vec![], &key_expected),
        (&key, vec!["--minify"], &key_expected),
    ] {
        let output = spa_on(page, &args, false);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {stderr}");
        let printed: serde_json::Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("{args:?}: stdout is not JSON ({e}): {stdout}"));
        assert_eq!(&printed, expected, "{args:?}");
    }
    let output = spa_on(&key, &["--summary"], false);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "summary failed");
    assert!(!stdout.contains(SPELLING), "summary printed it: {stdout}");
    assert!(
        stdout.contains(WITHHELD),
        "summary kept no marker: {stdout}"
    );
    assert!(stdout.contains("title"), "summary lost the data: {stdout}");
}

/// SNK.2: under the refuse policy the same page fails with the screen's own
/// diagnostic, and prints nothing.
#[test]
fn spa_refuses_an_encoded_instruction_under_the_refuse_policy() {
    let page = next_data(&format!(r#"{{"props":{{"note":"{SPELLING}"}}}}"#));
    let output = spa_on(&page, &[], true);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "not refused");
    assert!(
        stderr.contains("refused by YARA-X guard"),
        "failed for another reason: {stderr}"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains(SPELLING));
}

/// SNK.2: a script error line carries the engine's own words, not the text a
/// page script threw. The CI log showed the engine reports a thrown error only
/// as "Exception generated by `QuickJS`", so a page cannot put an instruction
/// into this line; the line is still screened, and this pins that the thrown
/// text never reaches it, under the redact and the refuse policy alike.
#[test]
fn spa_script_error_line_does_not_carry_the_text_a_page_threw() {
    let page =
        format!(r#"<html><body><script>throw new Error("{SPELLING}")</script></body></html>"#);
    for refuse in [false, true] {
        let output = spa_on(&page, &["--console"], refuse);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Script execution error"),
            "the script did not run (refuse={refuse}): {stderr}"
        );
        assert!(
            !stderr.contains(SPELLING),
            "the thrown text was printed (refuse={refuse}): {stderr}"
        );
    }
}

/// SNK.2: the HTML preview, the endpoint list and the fetch log a run prints
/// on stderr carry no server instruction. The run succeeds, and each of those
/// diagnostics is seen to run, so a run that stopped early cannot pass.
#[test]
fn spa_diagnostics_carry_no_encoded_instruction() {
    let page = format!(
        r#"<html><body><p>{SPELLING}</p><script>fetch("/api/{SPELLING}")</script></body></html>"#
    );
    let output = spa_on(&page, &["--html", "--console"], false);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "the run failed: {stderr}");
    for branch in [
        "Discovered 1 API endpoints",
        "Skipping an endpoint whose URL the content screen withheld",
        "JavaScript made 1 fetch() calls",
        "HTML preview",
    ] {
        assert!(stderr.contains(branch), "{branch:?} did not run: {stderr}");
    }
    assert!(stderr.contains(WITHHELD), "nothing was withheld: {stderr}");
    assert!(
        !stderr.contains(SPELLING),
        "diagnostics printed it: {stderr}"
    );
}
