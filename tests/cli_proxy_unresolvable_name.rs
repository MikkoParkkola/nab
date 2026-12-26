// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11415 PROXY.15: a name the proxy resolves is not looked up on this
//! machine first. The test runner of CI has no way to resolve an outside name
//! (a network namespace with no DNS), so a local lookup of the page host would
//! fail and the page would be refused before anything reached the proxy. With
//! the lookup gone, the proxy receives the tunnel request for the name.

#![cfg(unix)]
#![allow(deprecated)] // cargo_bin deprecation — replacement not yet stable

mod common;

use std::time::Duration;

use common::bench::{Bench, PROXY_ENV_VARS, Route};
use common::{nab_in, offline_profile};

/// An Apple Podcasts page (a name only the proxy can resolve here) fetched
/// with `--proxy`: the proxy is asked to tunnel to `podcasts.apple.com:443`.
/// On main the page host is looked up locally first, the lookup fails in the
/// runner, the request is refused, and the proxy sees nothing.
#[test]
fn an_apple_podcasts_url_behind_a_proxy_is_tunnelled_without_a_local_lookup() {
    let site = Bench::routed(Vec::<Route>::new());
    let profile = offline_profile();
    let mut command = nab_in(&profile);
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    let output = command
        .args([
            "fetch",
            "--proxy",
            &site.url(),
            "https://podcasts.apple.com/us/podcast/some-show/id123456?i=7890",
        ])
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs");
    let saw = site.requests();
    assert!(
        saw.iter()
            .any(|line| line.starts_with("CONNECT podcasts.apple.com:443")),
        "the proxy was not asked to tunnel to the page host: it saw {saw:?}; exit {}; stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}
