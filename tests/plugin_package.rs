// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The Claude Code plugin package is one folder with one manifest, one launch
//! command and one licence statement (MIK-7615, MIK-7616). The repository's own
//! validator, `scripts/validate_nab_plugin.py`, holds those rules; this test runs
//! it so a change to the package that breaks one fails in CI.
//!
//! Unix only: the validator checks file modes and runs under `python3`.

#![cfg(unix)]

use std::path::Path;
use std::process::Command;

#[test]
fn the_plugin_package_passes_its_validator() {
    let output = Command::new("python3")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/validate_nab_plugin.py"))
        .output()
        .expect("run python3");
    let report = String::from_utf8_lossy(&output.stdout);
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "the plugin validator failed:\n{report}\n{errors}"
    );
}
