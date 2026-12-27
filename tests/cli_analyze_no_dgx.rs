// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11454: the `--dgx` flag of `nab analyze` was removed together with the remote
//! diarize and vision route. It did nothing (it was documented as reserved), so
//! accepting it only misled; it is now an unknown argument.

#![allow(deprecated)] // cargo_bin deprecation — replacement not yet stable

mod common;

use common::nab;
use predicates::prelude::*;

#[test]
fn analyze_refuses_the_removed_dgx_flag() {
    nab()
        .args(["analyze", "talk.wav", "--dgx"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unexpected argument '--dgx'"));
}

#[test]
fn analyze_help_no_longer_mentions_dgx_offload() {
    nab()
        .args(["analyze", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("DGX").not());
}

/// It asked for the key of an online model and did nothing with it.
#[test]
fn analyze_refuses_the_removed_api_key_option() {
    nab()
        .args(["analyze", "talk.wav", "--api-key", "x"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unexpected argument '--api-key'"));
}
