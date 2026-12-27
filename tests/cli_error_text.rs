// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11395 S6b: an error `nab fetch` ends with shows a URL as its origin
//! only. The request goes to the hermetic bench proxy at a logical public
//! origin; the proxy answers with bytes that are no HTTP, so the request fails
//! and the error names the URL it went to.

#![allow(deprecated)] // cargo_bin deprecation — replacement not yet stable

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::bench::{Bench, ORIGIN_HOST, ORIGIN_URL, PROXY_ENV_VARS};
use common::{nab_in, offline_profile};

/// The words of a token the caller put in the URL it typed.
const SECRET: &str = "SECRET-S6B";

/// `nab fetch <origin>/<path>` through a proxy that answers no HTTP; returns
/// the exit success and stderr.
fn failing_fetch(path: &str) -> (bool, String) {
    let proxy = Bench::with_handler(Arc::new(|_request| b"this is no HTTP\r\n\r\n".to_vec()));
    let profile = offline_profile();
    let mut command = nab_in(&profile);
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    let output = command
        .env("HTTP_PROXY", proxy.url())
        .args(["fetch", "--cookies", "none", "--no-save"])
        .arg(format!("{ORIGIN_URL}{path}"))
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// The error that ends the command names the origin of the URL, and the path
/// and query the caller typed are not in it.
#[test]
fn a_failed_fetch_ends_with_the_origin_not_the_url() {
    let (success, stderr) = failing_fetch(&format!("/auth/{SECRET}?token={SECRET}"));
    assert!(!success, "the fetch should fail: {stderr}");
    assert!(
        stderr
            .split_once("Error:")
            .is_some_and(|(_, error)| error.contains(ORIGIN_HOST)),
        "the final error does not name the host: {stderr}"
    );
    assert!(
        !stderr.contains(SECRET),
        "the URL's path or query was printed: {stderr}"
    );
}
