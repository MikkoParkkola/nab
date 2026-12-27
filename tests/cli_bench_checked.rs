// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11415: `nab bench` sends each sample on the checked request path and
//! reports every URL it was given. A sample the address policy refuses is
//! counted, not a reason to stop: the other URLs still get their timings, the
//! refused one says that no sample succeeded, and the exit status says that
//! something failed. The pages come from the hermetic bench proxy.

#![allow(deprecated)] // cargo_bin deprecation — replacement not yet stable

mod common;

use common::bench::{Bench, ORIGIN_URL};

/// What one `nab bench` run printed and how it ended.
struct Printed {
    succeeded: bool,
    stdout: String,
    stderr: String,
}

/// A site where `/bad` redirects to the cloud metadata address and `/good`
/// answers a small page; every other request is recorded and refused.
fn site() -> Bench {
    Bench::with_handler(std::sync::Arc::new(|request: &str| {
        let line = request.lines().next().unwrap_or_default();
        if line.contains("/bad ") {
            b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        } else if line.contains("/reset") {
            // No answer at all: the connection closes.
            Vec::new()
        } else if line.contains("/good ") {
            common::bench::http_bytes_response("200 OK", Some("text/html"), b"<html>ok</html>")
        } else {
            common::bench::http_bytes_response("599 Unmapped", None, b"")
        }
    }))
}

/// Runs `nab bench <urls> --iterations 2` with the bench as the only proxy.
fn bench_urls(site: &Bench, urls: &str) -> Printed {
    let profile = common::offline_profile();
    let mut command = common::nab_in(&profile);
    for name in common::bench::PROXY_ENV_VARS {
        command.env_remove(name);
    }
    command.env("HTTP_PROXY", site.url());
    let output = command
        .args(["bench", urls, "--iterations", "2"])
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .expect("nab runs");
    Printed {
        succeeded: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// A refused URL does not hide the other one: both are reported, the refused
/// one with its count and no timing, the good one with timing, and the run
/// ends with a failure status.
#[test]
fn a_refused_url_is_reported_and_the_next_one_still_runs() {
    let site = site();
    let urls = format!("{ORIGIN_URL}/bad,{ORIGIN_URL}/good");
    let printed = bench_urls(&site, &urls);
    let all = format!("{}\n{}", printed.stdout, printed.stderr);
    assert!(!printed.succeeded, "the run reported success: {all}");
    assert!(
        printed.stdout.contains(&format!("📊 {ORIGIN_URL}/bad")),
        "the refused URL has no outcome: {all}"
    );
    assert!(
        printed.stdout.contains("no sample succeeded: 2 of 2"),
        "the refused samples are not counted: {all}"
    );
    assert!(
        printed.stdout.contains(&format!("📊 {ORIGIN_URL}/good")),
        "the second URL was not run: {all}"
    );
    let blocks: Vec<&str> = printed.stdout.split("📊 ").skip(1).collect();
    let block_of = |path: &str| {
        blocks
            .iter()
            .find(|block| block.starts_with(&format!("{ORIGIN_URL}{path}")))
            .copied()
            .unwrap_or_else(|| panic!("no block for {path}: {all}"))
    };
    assert!(
        !block_of("/bad").contains("Avg:"),
        "the refused URL has timing: {all}"
    );
    assert!(block_of("/good").contains("Avg:"), "no timing: {all}");
    let metadata: Vec<String> = site
        .requests()
        .into_iter()
        .filter(|line| line.contains("169.254.169.254"))
        .collect();
    assert!(
        metadata.is_empty(),
        "the metadata address was requested: {metadata:?}"
    );
    // The redirect itself was asked for (so the refusal is of the hop, not of
    // some other failure), and the printed cause is the address policy's.
    assert!(
        site.requests().iter().any(|line| line.contains("/bad ")),
        "the first request was not seen: {all}"
    );
    assert!(
        printed.stdout.contains("SSRF"),
        "not an address refusal: {all}"
    );
}

/// The first error of a failed sample is printed with the address reduced to
/// its origin: the signed part of the URL asked for is not echoed back.
#[test]
fn a_failed_samples_error_does_not_echo_the_signed_address() {
    let site = site();
    let printed = bench_urls(&site, &format!("{ORIGIN_URL}/reset/a/b?token=SECRET-11482"));
    let all = format!("{}\n{}", printed.stdout, printed.stderr);
    assert!(!printed.succeeded, "the run reported success: {all}");
    let outcome = printed
        .stdout
        .lines()
        .find(|line| line.contains("no sample succeeded"))
        .unwrap_or_else(|| panic!("no outcome line: {all}"));
    assert!(!outcome.contains("SECRET-11482"), "{outcome}");
    assert!(!outcome.contains("/a/b"), "{outcome}");
    // The fixture did receive the signed request (so the failure is that
    // request's), and the line says where it went: the origin is kept.
    assert!(
        site.requests()
            .iter()
            .any(|line| line.contains("token=SECRET-11482")),
        "the signed request was not seen: {all}"
    );
    assert!(
        outcome.contains(ORIGIN_URL),
        "the origin is gone: {outcome}"
    );
}
