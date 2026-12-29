// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11415: a media URL is not downloaded directly when the caller routed the
//! fetch. `--proxy`, `--tor` or a proxy variable in the environment send the
//! page through the proxy; the transcription downloader (yt-dlp) is not routed
//! by nab's setting, so with one in force the media route is not taken: the page
//! is fetched as any page, through the proxy, and one line on stderr says the
//! transcription was skipped. The downloader is a stub on `PATH` that leaves a
//! marker when it runs. A page that lists videos (MIK-12045) uses the same
//! downloader, under the same condition.

#![cfg(unix)]
#![allow(deprecated)] // cargo_bin deprecation — replacement not yet stable

mod common;

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use common::bench::{Bench, ORIGIN_URL, PROXY_ENV_VARS, Route};
use common::{nab_in, offline_profile};

/// Leaves the marker; asked for a list it prints one video, else it fails.
const STUB: &str = r#"#!/bin/sh
: > "$STUB_MARKER"
case "$*" in
*"--flat-playlist"*"-- https://www.youtube.com/playlist?list=PL1")
    echo '{"title":"First video","channel":"Ann","duration":61,"url":"https://www.youtube.com/watch?v=1"}'
    exit 0 ;;
esac
exit 1
"#;

/// What one `nab fetch` of a media URL did.
struct Run {
    stdout: String,
    stderr: String,
    status: String,
    downloader_ran: bool,
    proxy_saw: Vec<String>,
}

impl Run {
    /// What every failure message carries: how the run ended, what it printed
    /// and what the proxy saw.
    fn context(&self) -> String {
        format!(
            "exit {}; stderr: {}; the proxy saw: {:?}",
            self.status, self.stderr, self.proxy_saw
        )
    }

    /// How many stderr lines say the transcription was skipped because of
    /// `setting`.
    fn skipped_lines_naming(&self, setting: &str) -> usize {
        self.stderr
            .lines()
            .filter(|line| line.contains("transcription skipped") && line.contains(setting))
            .count()
    }
}

/// Runs `nab fetch <extra args> <origin>/clip.mp3` with a stub downloader on
/// `PATH`. `proxy_env` sets a proxy variable; the hermetic proxy answers the page.
fn fetch_media(args: &[&str], proxy_env: Option<&str>) -> Run {
    fetch_media_at(&format!("{ORIGIN_URL}/clip.mp3"), args, proxy_env)
}

/// [`fetch_media`] for any media URL.
fn fetch_media_at(media_url: &str, args: &[&str], proxy_env: Option<&str>) -> Run {
    let site = Bench::routed(vec![Route::ok("/clip.mp3", "audio/mpeg", b"x".to_vec())]);
    let stubs = tempfile::tempdir().expect("a stub dir");
    let marker = stubs.path().join("downloader-ran");
    for name in ["yt-dlp", "uvx"] {
        let path = stubs.path().join(name);
        std::fs::write(&path, STUB).expect("a stub");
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
    full.push(media_url.to_owned());
    let output = command
        .env("PATH", format!("{}:/usr/bin:/bin", stubs.path().display()))
        .env("STUB_MARKER", &marker)
        .args(&full)
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs");
    Run {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        status: output.status.to_string(),
        downloader_ran: marker.exists(),
        proxy_saw: site.requests(),
    }
}

#[test]
fn a_media_url_with_proxy_is_fetched_through_it_and_never_downloaded_directly() {
    let run = fetch_media(&["--proxy", "PROXY"], None);
    assert!(!run.downloader_ran, "the downloader ran: {}", run.context());
    assert!(
        run.proxy_saw.iter().any(|line| line.contains("/clip.mp3")),
        "the page did not go through the proxy: {}",
        run.context()
    );
    assert_eq!(
        run.skipped_lines_naming("--proxy"),
        1,
        "expected one transcription-skipped line naming --proxy: {}",
        run.context()
    );
}

#[test]
fn a_media_url_with_tor_is_never_downloaded_directly() {
    let run = fetch_media(&["--tor"], None);
    assert!(!run.downloader_ran, "the downloader ran: {}", run.context());
    assert_eq!(
        run.skipped_lines_naming("--tor"),
        1,
        "expected one transcription-skipped line naming --tor: {}",
        run.context()
    );
}

#[test]
fn a_media_url_with_a_proxy_variable_is_fetched_through_it_and_never_downloaded_directly() {
    let run = fetch_media(&[], Some("HTTP_PROXY"));
    assert!(!run.downloader_ran, "the downloader ran: {}", run.context());
    assert!(
        run.proxy_saw.iter().any(|line| line.contains("/clip.mp3")),
        "the page did not go through the proxy: {}",
        run.context()
    );
    assert_eq!(
        run.skipped_lines_naming("HTTP_PROXY"),
        1,
        "expected one transcription-skipped line naming HTTP_PROXY: {}",
        run.context()
    );
}

/// Control: with no routing setting the media route still runs the downloader.
#[test]
fn a_media_url_with_no_routing_setting_still_takes_the_media_route() {
    let run = fetch_media(&[], None);
    assert!(
        run.downloader_ran,
        "the media route was not taken: {}",
        run.context()
    );
}

/// An Apple Podcasts episode takes the same condition: its lookup and download
/// are nab's own, but the media route is one step, so a routing setting keeps
/// it off too (the lookup honours the environment route only, not the flags).
/// That the episode page then goes through the proxy is asserted by the
/// MIK-11415 PROXY.15 test
/// `an_apple_podcasts_url_behind_a_proxy_is_tunnelled_without_a_local_lookup`
/// (`tests/cli_proxy_unresolvable_name.rs`): it needs a name the test runner
/// cannot resolve, which is the lookup that change removes.
#[test]
fn an_apple_podcasts_episode_with_proxy_takes_the_generic_route_too() {
    let run = fetch_media_at(
        "https://podcasts.apple.com/us/podcast/some-show/id123456?i=7890",
        &["--proxy", "PROXY"],
        None,
    );
    assert!(!run.downloader_ran, "the downloader ran: {}", run.context());
    assert_eq!(
        run.skipped_lines_naming("--proxy"),
        1,
        "expected one transcription-skipped line naming --proxy: {}",
        run.context()
    );
}

#[test]
fn a_playlist_is_listed_and_not_transcribed() {
    let list = "https://www.youtube.com/playlist?list=PL1";
    let run = fetch_media_at(list, &["--no-save"], None);
    assert!(
        run.stdout.contains("1. **First video** — Ann (1:01)"),
        "stdout: {}; {}",
        run.stdout,
        run.context()
    );
    let run = fetch_media_at(list, &["--no-save", "--proxy", "PROXY"], None);
    assert!(!run.downloader_ran, "the downloader ran: {}", run.context());
}
