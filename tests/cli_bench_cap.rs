//! MIK-11469: `nab bench` reads each answer under the 10 MiB size cap, as
//! `nab fetch` does, times the sample to the cap, and says how many samples were
//! cut. The pages come from the hermetic bench proxy at a logical public
//! origin; nothing leaves the machine.

#![allow(deprecated)] // cargo_bin deprecation — replacement not yet stable

mod common;

use std::time::Duration;

use common::bench::{Bench, ORIGIN_URL, PROXY_ENV_VARS, Route};
use common::nab_in;

const CAP: usize = 10 * 1024 * 1024;

/// A fresh profile whose browser-version cache is current, so the first use
/// makes no request around the bench proxy (the same seeding as
/// tests/bench_hermetic.rs).
fn offline_profile() -> tempfile::TempDir {
    let profile = tempfile::tempdir().expect("profile directory");
    let versions = serde_json::to_string(&nab::fingerprint::autoupdate::BrowserVersions::default())
        .expect("serialize the default browser versions");
    for dir in [".config/nab", "Library/Application Support/nab"] {
        let dir = profile.path().join(dir);
        std::fs::create_dir_all(&dir).expect("create the config directory");
        std::fs::write(dir.join("versions.json"), &versions).expect("seed the version cache");
    }
    profile
}

/// Runs `nab bench <origin>/page --iterations 2`; returns stdout.
fn bench(page: Vec<u8>) -> String {
    let proxy = Bench::routed(vec![Route::ok("/page", "text/html", page)]);
    let profile = offline_profile();
    let mut command = nab_in(&profile);
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    let output = command
        .env("HTTP_PROXY", proxy.url())
        .args(["bench", &format!("{ORIGIN_URL}/page"), "--iterations", "2"])
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs");
    assert!(
        output.status.success(),
        "the benchmark failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A page over the cap still times: each sample is read to the cap, and the
/// result says that both of the two were cut.
#[test]
fn a_page_over_the_cap_is_timed_to_the_cap_and_said_to_be_cut() {
    let out = bench(vec![b' '; CAP + 1]);
    assert!(out.contains("Avg:"), "no timing printed: {out}");
    assert!(
        out.contains(&format!("Cut at the {CAP}-byte cap: 2 of 2 iterations")),
        "the cut samples are not named: {out}"
    );
}

/// A page under the cap says nothing about a cut (the control).
#[test]
fn a_page_under_the_cap_has_no_cut_line() {
    let out = bench(b"<html><body>small</body></html>".to_vec());
    assert!(out.contains("Avg:"), "no timing printed: {out}");
    assert!(!out.contains("Cut at"), "a cut was reported: {out}");
}
