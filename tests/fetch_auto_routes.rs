// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11463 A2: a route the URL picks for the user (media transcription, the
//! site reader) never answers instead of the request the user typed. A method
//! other than GET, `--data` or `--add-header` makes the route step aside, and
//! the plain fetch sends exactly that request. The transcriber is stood in for
//! by a fake `yt-dlp` on a temporary PATH that logs each call and fails, so a
//! run that reaches it is seen, and nothing goes to the network: the target is
//! a loopback address, which the plain fetch refuses before connecting.
//!
//! Limit, said plainly: the request the plain fetch then sends (method, body,
//! header) is not observed here, because a loopback target cannot be reached
//! and a proxy keeps the media route from running at all; the unit tests of
//! `media_route_applies` and `reader_route_applies` cover the decision for
//! each option, and the plain fetch's own request tests cover the request.

#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use common::bench::PROXY_ENV_VARS;
use common::nab;

const MEDIA_URL: &str = "http://127.0.0.1:9/clip.mp4";

/// A directory holding a `yt-dlp` that notes each call in `log` and fails.
fn fake_downloader(dir: &Path, log: &Path) {
    let script = dir.join("yt-dlp");
    let body = format!("#!/bin/sh\necho called >> '{}'\nexit 1\n", log.display());
    fs::write(&script, body).expect("write the fake downloader");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("make it executable");
}

struct Outcome {
    stderr: String,
    code: Option<i32>,
    downloader_calls: usize,
}

/// `nab fetch <extra> <media url>`, with the fake downloader first on PATH.
fn fetch_media_url(extra: &[&str]) -> Outcome {
    let tools = tempfile::tempdir().expect("tools dir");
    let log = tools.path().join("calls.log");
    fake_downloader(tools.path(), &log);
    let mut command = nab();
    command.env("NAB_NO_TELEMETRY", "1");
    command.env("PATH", tools.path());
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    command
        .arg("fetch")
        .args(["--no-save", "--cookies", "none"]);
    command.args(extra);
    command.arg(MEDIA_URL);
    let output = command
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs");
    let calls = fs::read_to_string(&log).unwrap_or_default();
    Outcome {
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        code: output.status.code(),
        downloader_calls: calls.lines().count(),
    }
}

#[test]
fn a_media_url_with_a_request_shape_option_is_not_transcribed() {
    let cases: [&[&str]; 3] = [
        &["--method", "POST"],
        &["--data", "a=b"],
        &["--add-header", "X-Test: 1"],
    ];
    for extra in cases {
        let seen = fetch_media_url(extra);
        assert_eq!(
            seen.downloader_calls, 0,
            "{extra:?}: it was transcribed: {}",
            seen.stderr
        );
        assert!(
            !seen.stderr.contains("media route"),
            "{extra:?}: {}",
            seen.stderr
        );
        assert_plain_fetch_ran(extra, &seen);
    }
}

/// The run went on to the plain fetch, which refuses the loopback target and
/// ends with an ordinary error: not an argument error (code 2, usage text) and
/// not a run that never reached a fetch.
fn assert_plain_fetch_ran(extra: &[&str], seen: &Outcome) {
    assert!(seen.code.is_some(), "{extra:?}: killed: {}", seen.stderr);
    assert_ne!(
        seen.code,
        Some(0),
        "{extra:?}: it succeeded: {}",
        seen.stderr
    );
    assert_ne!(
        seen.code,
        Some(2),
        "{extra:?}: a usage error: {}",
        seen.stderr
    );
    assert!(
        !seen.stderr.contains("Usage:") && !seen.stderr.contains("unexpected argument"),
        "{extra:?}: {}",
        seen.stderr
    );
    assert!(
        seen.stderr.contains("127.0.0.1") || seen.stderr.to_lowercase().contains("blocked"),
        "{extra:?}: the plain fetch's refusal is not in: {}",
        seen.stderr
    );
}

#[test]
fn a_plain_media_url_still_goes_to_the_transcriber() {
    let seen = fetch_media_url(&[]);
    assert_eq!(seen.downloader_calls, 1, "{}", seen.stderr);
    // The transcript never came back, so no line says the URL was transcribed.
    assert!(
        !seen.stderr.contains("this URL was read by the media route"),
        "{}",
        seen.stderr
    );
}

#[test]
fn a_media_url_with_no_transcribe_never_reaches_the_transcriber() {
    let seen = fetch_media_url(&["--no-transcribe"]);
    assert_eq!(seen.downloader_calls, 0, "{}", seen.stderr);
}
