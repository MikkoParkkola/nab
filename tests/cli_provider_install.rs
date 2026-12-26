// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11469: `nab provider install <url>` reads the manifest and the module
//! under the 10 MiB size cap. The answers come from the hermetic bench proxy at
//! a logical public origin; nothing leaves the machine. A refusal names the
//! cap and installs nothing.

#![allow(deprecated)] // cargo_bin deprecation — replacement not yet stable

mod common;

use std::path::Path;
use std::time::Duration;

use common::bench::{Bench, ORIGIN_URL, PROXY_ENV_VARS, Route};
use common::{nab_in, offline_profile};
use tempfile::TempDir;

const CAP: usize = 10 * 1024 * 1024;

/// A manifest the installer accepts (the example provider's).
const MANIFEST: &str = r#"
name = "cap-test"
version = "0.1.0"
description = "A provider used by a test"
author = "nab test"
url_patterns = ["example\\.com/.*"]
"#;

/// Runs `nab provider install` for `<origin>/p.wasm` with a fresh profile;
/// returns the exit success, the stderr text, and the profile (kept alive).
fn install(bench: &Bench) -> (bool, String, TempDir) {
    let profile = offline_profile();
    let mut command = nab_in(&profile);
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    let output = command
        .env("HTTP_PROXY", bench.url())
        .args(["provider", "install"])
        .arg(format!("{ORIGIN_URL}/p.wasm"))
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        profile,
    )
}

/// The `wasm_providers` directory below `root`, if there is one, and every file
/// or directory below it.
fn installed_entries(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, below_providers: bool, found: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_providers = path.is_dir() && entry.file_name() == "wasm_providers";
            if below_providers || is_providers {
                found.push(path.display().to_string());
            }
            if path.is_dir() {
                walk(&path, below_providers || is_providers, found);
            }
        }
    }
    let mut found = Vec::new();
    walk(root, false, &mut found);
    found
}

/// A manifest over the cap is refused with the cap named.
#[test]
fn a_manifest_over_the_cap_is_refused_naming_the_cap() {
    let bench = Bench::routed(vec![Route::ok(
        "/p.manifest.toml",
        "application/toml",
        vec![b'#'; CAP + 1],
    )]);
    let (succeeded, stderr, profile) = install(&bench);
    assert!(!succeeded, "the install went through: {stderr}");
    assert!(
        stderr.contains(&format!("{CAP}-byte cap")),
        "the cap is not named: {stderr}"
    );
    assert!(
        installed_entries(profile.path()).is_empty(),
        "something was installed"
    );
}

/// A module over the cap, after a good manifest, is refused with the cap named
/// and nothing is written: not the manifest, not a part of the module.
#[test]
fn a_module_over_the_cap_after_a_good_manifest_installs_nothing() {
    let bench = Bench::routed(vec![
        Route::ok("/p.manifest.toml", "application/toml", MANIFEST),
        Route::ok("/p.wasm", "application/wasm", vec![0u8; CAP + 1]),
    ]);
    let (succeeded, stderr, profile) = install(&bench);
    assert!(!succeeded, "the install went through: {stderr}");
    assert!(
        stderr.contains(&format!("{CAP}-byte cap")),
        "the cap is not named: {stderr}"
    );
    assert!(
        installed_entries(profile.path()).is_empty(),
        "something was installed: {:?}",
        installed_entries(profile.path())
    );
}
