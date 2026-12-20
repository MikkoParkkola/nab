// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! MIK-11415: a media URL is not downloaded directly when the caller routed the
//! fetch. `--proxy`, `--tor` or a proxy variable in the environment send the
//! page through the proxy; the transcription downloader (yt-dlp) is not routed
//! by nab's setting, so with one in force the media route is not taken: the page
//! is fetched as any page, through the proxy, and one line on stderr says the
//! transcription was skipped. The downloader is a stub on `PATH` that leaves a
//! marker when it runs.

#![cfg(unix)]
#![allow(deprecated)] // cargo_bin deprecation — replacement not yet stable

mod common;

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use common::bench::{Bench, ORIGIN_URL, PROXY_ENV_VARS, Route};
use common::{nab_in, offline_profile};

/// What one `nab fetch` of a media URL did.
struct Run {
    stderr: String,
    downloader_ran: bool,
    proxy_saw: Vec<String>,
}

/// Runs `nab fetch <extra args> <origin>/clip.mp3` with a stub downloader on
/// `PATH`. `proxy_env` sets a proxy variable; the hermetic proxy answers the page.
fn fetch_media(args: &[&str], proxy_env: Option<&str>) -> Run {
    let site = Bench::routed(vec![Route::ok("/clip.mp3", "audio/mpeg", b"x".to_vec())]);
    let stubs = tempfile::tempdir().expect("a stub dir");
    let marker = stubs.path().join("downloader-ran");
    for name in ["yt-dlp", "uvx"] {
        let path = stubs.path().join(name);
        std::fs::write(&path, "#!/bin/sh\n: > \"$STUB_MARKER\"\nexit 1\n").expect("a stub");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let profile = offline_profile();
    let mut command = nab_in(&profile);
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    if let Some(variable) = proxy_env {
        command.env(variable, site.url());
    }
    let proxy_flag = site.url();
    let mut full: Vec<String> = vec!["fetch".to_owned()];
    for arg in args {
        full.push(if *arg == "PROXY" {
            proxy_flag.clone()
        } else {
            (*arg).to_owned()
        });
    }
    full.push(format!("{ORIGIN_URL}/clip.mp3"));
    let output = command
        .env("PATH", format!("{}:/usr/bin:/bin", stubs.path().display()))
        .env("STUB_MARKER", &marker)
        .args(&full)
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs");
    Run {
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        downloader_ran: marker.exists(),
        proxy_saw: site.requests(),
    }
}

#[test]
fn a_media_url_with_proxy_is_fetched_through_it_and_never_downloaded_directly() {
    let run = fetch_media(&["--proxy", "PROXY"], None);
    assert!(!run.downloader_ran, "the downloader ran: {}", run.stderr);
    assert!(
        run.proxy_saw.iter().any(|line| line.contains("/clip.mp3")),
        "the page did not go through the proxy: {:?}",
        run.proxy_saw
    );
    assert!(
        run.stderr.contains("transcription") && run.stderr.contains("--proxy"),
        "no line says the transcription was skipped: {}",
        run.stderr
    );
}

#[test]
fn a_media_url_with_tor_is_never_downloaded_directly() {
    let run = fetch_media(&["--tor"], None);
    assert!(!run.downloader_ran, "the downloader ran: {}", run.stderr);
    assert!(
        run.stderr.contains("transcription") && run.stderr.contains("--tor"),
        "no line says the transcription was skipped: {}",
        run.stderr
    );
}

#[test]
fn a_media_url_with_a_proxy_variable_is_fetched_through_it_and_never_downloaded_directly() {
    let run = fetch_media(&[], Some("HTTP_PROXY"));
    assert!(!run.downloader_ran, "the downloader ran: {}", run.stderr);
    assert!(
        run.proxy_saw.iter().any(|line| line.contains("/clip.mp3")),
        "the page did not go through the proxy: {:?}",
        run.proxy_saw
    );
    assert!(
        run.stderr.contains("transcription") && run.stderr.contains("HTTP_PROXY"),
        "no line says the transcription was skipped: {}",
        run.stderr
    );
}

/// Control: with no routing setting the media route still runs the downloader.
#[test]
fn a_media_url_with_no_routing_setting_still_takes_the_media_route() {
    let run = fetch_media(&[], None);
    assert!(
        run.downloader_ran,
        "the media route was not taken: {}",
        run.stderr
    );
}
