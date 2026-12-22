//! MIK-11463 A2: a route the URL picks for the user (media transcription, the
//! site reader) never answers instead of the request the user typed. A method
//! other than GET, `--data` or `--add-header` makes the route step aside, and
//! the plain fetch sends exactly that request. A media URL that is only
//! fetched plainly still goes to the transcriber, and the transcriber is
//! stood in for by a fake `yt-dlp` on a temporary PATH that logs each call.
//!
//! The media URL points at the bench directly (loopback is admitted for these
//! runs), because a proxy already keeps the media route from running.

#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use common::bench::{Bench, PROXY_ENV_VARS, Route};
use common::nab;

/// A directory holding a `yt-dlp` that notes each call in `log` and fails.
fn fake_downloader(dir: &Path, log: &Path) {
    let script = dir.join("yt-dlp");
    let body = format!("#!/bin/sh\necho called >> '{}'\nexit 1\n", log.display());
    fs::write(&script, body).expect("write the fake downloader");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("make it executable");
}

struct Outcome {
    stderr: String,
    requests: Vec<String>,
    downloader_calls: usize,
}

/// `nab fetch <extra> <bench>/clip.mp4`, with the fake downloader first on PATH.
fn fetch_media_url(extra: &[&str]) -> Outcome {
    let bench = Bench::routed(vec![Route::html("/clip.mp4", "<p>a page</p>")]);
    let tools = tempfile::tempdir().expect("tools dir");
    let log = tools.path().join("calls.log");
    fake_downloader(tools.path(), &log);
    let mut command = nab();
    command.env("NAB_NO_TELEMETRY", "1");
    command.env("NAB_SSRF_ALLOW_PRIVATE", "1");
    command.env("PATH", tools.path());
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    command
        .arg("fetch")
        .args(["--no-save", "--cookies", "none"]);
    command.args(extra);
    command.arg(format!("{}/clip.mp4", bench.url()));
    let output = command
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs");
    let calls = fs::read_to_string(&log).unwrap_or_default();
    Outcome {
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        requests: bench.requests(),
        downloader_calls: calls.lines().count(),
    }
}

#[test]
fn a_media_url_with_a_request_shape_option_is_fetched_as_typed() {
    let cases: [(&[&str], &str); 3] = [
        (&["--method", "POST"], "POST"),
        (&["--data", "a=b"], "POST"),
        (&["--add-header", "X-Test: 1"], "GET"),
    ];
    for (extra, method) in cases {
        let seen = fetch_media_url(extra);
        assert_eq!(seen.downloader_calls, 0, "{extra:?}: it was transcribed");
        let sent = seen
            .requests
            .iter()
            .any(|line| line.starts_with(&format!("{method} ")) && line.contains("/clip.mp4"));
        assert!(
            sent,
            "{extra:?}: no {method} request in {:?}",
            seen.requests
        );
        assert!(
            !seen.stderr.contains("media route"),
            "{extra:?}: {}",
            seen.stderr
        );
    }
}

#[test]
fn a_plain_media_url_still_goes_to_the_transcriber() {
    let seen = fetch_media_url(&[]);
    assert_eq!(seen.downloader_calls, 1, "{}", seen.stderr);
    // The transcript never came back, so the page is fetched and no line says
    // the URL was transcribed.
    assert!(
        !seen.stderr.contains("this URL was transcribed"),
        "{}",
        seen.stderr
    );
}

#[test]
fn a_media_url_with_no_transcribe_is_fetched_plainly() {
    let seen = fetch_media_url(&["--no-transcribe"]);
    assert_eq!(seen.downloader_calls, 0, "{}", seen.stderr);
    assert!(
        seen.requests.iter().any(|line| line.starts_with("GET ")),
        "{:?}",
        seen.requests
    );
}
