// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-6365: `nab fetch --stealth` refuses, before any request, everything that
//! is not a GET over https to a host the operator listed in
//! `NAB_STEALTH_ALLOWLIST`. Nothing here reaches a network: every case ends at
//! a refusal, and a listed host is a documentation-range name that never
//! resolves. These cases need the `impersonate` feature: without it the route
//! refuses everything with one message of its own.

#![cfg(feature = "impersonate")]

mod common;

use std::process::Output;

use common::bench::PROXY_ENV_VARS;

/// Run `nab fetch ARGS...` with the allow list `list` (none when `None`) and
/// no proxy variable.
fn run(list: Option<&str>, args: &[&str]) -> Output {
    let mut command = common::nab();
    for var in PROXY_ENV_VARS {
        command.env_remove(var);
    }
    command.env_remove("NAB_STEALTH_ALLOWLIST");
    if let Some(list) = list {
        command.env("NAB_STEALTH_ALLOWLIST", list);
    }
    command.arg("fetch").args(args).output().unwrap()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Refused: failed, nothing on stdout, the message names `reason`.
fn assert_refused(output: &Output, reason: &str) {
    let stderr = stderr_of(output);
    assert!(!output.status.success(), "not refused: {stderr}");
    assert!(output.stdout.is_empty(), "stdout: {:?}", output.stdout);
    assert!(stderr.contains("--stealth: refused,"), "{stderr}");
    assert!(stderr.contains(reason), "expected '{reason}' in: {stderr}");
}

#[test]
fn no_list_means_every_host_is_refused_even_linkedin() {
    for url in ["https://www.linkedin.com/in/x", "https://example.test/"] {
        let output = run(None, &[url, "--stealth", "--cookies", "none"]);
        assert_refused(&output, "NAB_STEALTH_ALLOWLIST");
    }
}

#[test]
fn a_host_the_list_does_not_hold_is_refused() {
    let output = run(
        Some("partner.test"),
        &["https://other.test/", "--stealth", "--cookies", "none"],
    );
    assert_refused(&output, "NAB_STEALTH_ALLOWLIST");
}

#[test]
fn a_listed_host_still_needs_https_and_no_user_info() {
    let list = Some("partner.test");
    let output = run(
        list,
        &["http://www.partner.test/", "--stealth", "--cookies", "none"],
    );
    assert_refused(&output, "not https");
    let output = run(
        list,
        &[
            "https://ada:pw@www.partner.test/",
            "--stealth",
            "--cookies",
            "none",
        ],
    );
    assert_refused(&output, "user info");
    assert!(!stderr_of(&output).contains("pw"), "{}", stderr_of(&output));
}

#[test]
fn a_proxy_or_tor_is_refused_on_this_route() {
    let url = "https://www.partner.test/";
    for extra in [vec!["--proxy", "http://192.0.2.9:3128"], vec!["--tor"]] {
        let mut args = vec![url, "--stealth", "--cookies", "none"];
        args.extend(extra);
        assert_refused(&run(Some("partner.test"), &args), "a proxy");
    }
    let mut command = common::nab();
    for var in PROXY_ENV_VARS {
        command.env_remove(var);
    }
    let output = command
        .env("NAB_STEALTH_ALLOWLIST", "partner.test")
        .env("HTTPS_PROXY", "http://192.0.2.9:3128")
        .args(["fetch", url, "--stealth", "--cookies", "none"])
        .output()
        .unwrap();
    assert_refused(&output, "a proxy");
}

#[test]
fn options_this_route_cannot_honour_are_refused() {
    let url = "https://www.partner.test/";
    let cases: [(&[&str], &str); 11] = [
        (&["-X", "POST"], "GET"),
        (&["-X", "get"], "GET"),
        (&["--headers"], "--headers"),
        (&["--capture-cookies"], "--capture-cookies"),
        (&["-o", "page.md"], "-o is not supported"),
        (&["--render"], "--render"),
        (
            &["--warmup-url", "https://www.partner.test/w"],
            "--warmup-url",
        ),
        (&["--interactive"], "--interactive"),
        (&["-d", "a=b"], "--data"),
        (&["--add-header", "X-A: 1"], "--add-header"),
        (&["--1password"], "--1password"),
    ];
    for (extra, reason) in cases {
        let mut args = vec![url, "--stealth", "--cookies", "none"];
        args.extend(extra);
        assert_refused(&run(Some("partner.test"), &args), reason);
    }
}

#[test]
fn the_flag_appears_in_the_help_and_the_repeatable_option_does_not() {
    let help = String::from_utf8_lossy(&run(None, &["--help"]).stdout).into_owned();
    assert!(help.contains("--stealth"), "{help}");
    assert!(help.contains("NAB_STEALTH_ALLOWLIST"), "{help}");
    assert!(!help.contains("--stealth-allow-domain"), "{help}");
    let output = run(
        None,
        &["https://x.test/", "--stealth-allow-domain", "x.test"],
    );
    assert!(!output.status.success());
}
