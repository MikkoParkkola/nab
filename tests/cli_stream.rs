// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Integration tests for the `nab stream` command.
//!
//! Streaming tests are limited to argument validation and `--info` mode
//! (which queries metadata without downloading). Actual media downloads
//! are not tested because they require significant bandwidth and time.

#![allow(deprecated)] // cargo_bin deprecation — replacement not yet stable

mod common;

use assert_cmd::Command;
use common::nab;
use predicates::prelude::*;

// ─── Argument validation ─────────────────────────────────────────────────────

#[test]
fn stream_missing_source_fails() {
    nab()
        .arg("stream")
        .assert()
        .failure()
        .stderr(predicate::str::contains("<SOURCE>"));
}

#[test]
fn stream_missing_id_fails() {
    nab()
        .args(["stream", "generic"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("<ID>"));
}

#[test]
fn stream_url_alone_is_enough() {
    nab()
        .args(["stream", "https://example.com/stream.m3u8", "--info"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Manifest: https://example.com/stream.m3u8",
        ));
}

#[test]
fn stream_unknown_source_lists_every_name_and_alias() {
    nab()
        .args(["stream", "nosuchsource", "x"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "yle, svt, nrk, dr, generic, hls, dash",
        ));
}

#[test]
fn stream_help_shows_all_options() {
    nab()
        .args(["stream", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--quality"))
        .stdout(predicate::str::contains("--native"))
        .stdout(predicate::str::contains("--ffmpeg"))
        .stdout(predicate::str::contains("--info"))
        .stdout(predicate::str::contains("--list"))
        .stdout(predicate::str::contains("--duration"))
        .stdout(predicate::str::contains("--player"));
}

#[cfg(unix)]
#[test]
fn stream_info_piped_to_closed_stdout_exits_cleanly() {
    let profile = tempfile::tempdir().expect("profile dir");
    let mut shell = std::process::Command::new("bash");
    common::use_profile(&mut shell, profile.path());
    shell
        .arg("-c")
        .arg("set -o pipefail; \"$NAB_BIN\" stream generic https://example.com/stream.m3u8 --info | true")
        .env("NAB_BIN", env!("CARGO_BIN_EXE_nab"));

    Command::from_std(shell)
        .assert()
        .success()
        .stderr(predicate::str::contains("panicked").not());
}

// ─── Analyze/Annotate argument validation ────────────────────────────────────

#[test]
fn analyze_missing_video_fails() {
    nab()
        .arg("analyze")
        .assert()
        .failure()
        .stderr(predicate::str::contains("<VIDEO>"));
}

#[test]
fn annotate_missing_video_fails() {
    nab()
        .arg("annotate")
        .assert()
        .failure()
        .stderr(predicate::str::contains("<VIDEO>"));
}

#[test]
fn annotate_missing_output_fails() {
    nab()
        .args(["annotate", "input.mp4"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("<OUTPUT>"));
}
