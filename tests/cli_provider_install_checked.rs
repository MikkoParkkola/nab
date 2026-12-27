// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11482: provider install builds its manifest and module addresses from
//! the URL's path and sends both on the checked request path. The answers come
//! from the hermetic bench proxy at a logical public origin.

#![allow(deprecated)] // cargo_bin deprecation — replacement not yet stable

mod common;

use common::bench::{Bench, ORIGIN_URL, Route};

/// A manifest the installer accepts.
const MANIFEST: &str = "name = \"checked-test\"\nversion = \"0.1.0\"\ndescription = \"A provider used by a test\"\nauthor = \"nab test\"\nurl_patterns = [\"example\\\\.com/.*\"]\n";

/// What one `nab provider install <url>` left behind.
struct Run {
    succeeded: bool,
    stderr: String,
    profile: tempfile::TempDir,
}

/// Runs `nab provider install <url>` with the bench as the only proxy.
fn install_at(bench: &Bench, url: &str) -> Run {
    let profile = common::offline_profile();
    let mut command = common::nab_in(&profile);
    for name in common::bench::PROXY_ENV_VARS {
        command.env_remove(name);
    }
    command.env("HTTP_PROXY", bench.url());
    let output = command
        .args(["provider", "install", url])
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .expect("nab runs");
    Run {
        succeeded: output.status.success(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        profile,
    }
}

/// Whether anything was written below a `wasm_providers` directory.
fn installed_anything(profile: &tempfile::TempDir) -> bool {
    fn below_providers(dir: &std::path::Path) -> bool {
        std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                let path = entry.path();
                if path.is_dir() && entry.file_name() == "wasm_providers" {
                    std::fs::read_dir(&path).is_ok_and(|mut inner| inner.next().is_some())
                } else {
                    path.is_dir() && below_providers(&path)
                }
            })
        })
    }
    below_providers(profile.path())
}

/// WASMURL.1 and WASMURL.3: a URL with no path (a bare host, or just `/`) is
/// refused with a message saying a path is needed, and nothing is requested.
/// The two addresses are never made by gluing text onto the host.
#[test]
fn a_url_with_no_path_is_refused_and_nothing_is_requested() {
    for url in [ORIGIN_URL.to_owned(), format!("{ORIGIN_URL}/")] {
        let bench = Bench::routed(vec![]);
        let run = install_at(&bench, &url);
        assert!(!run.succeeded, "{url}: installed anyway: {}", run.stderr);
        assert!(
            run.stderr.contains("needs a path"),
            "{url}: the message does not say a path is needed: {}",
            run.stderr
        );
        assert!(bench.requests().is_empty(), "{url}: a request was sent");
        assert!(!installed_anything(&run.profile), "{url}: wrote files");
    }
}

/// An error status on the module installs nothing and names the status.
#[test]
fn a_module_answering_an_error_status_installs_nothing() {
    let mut missing = Route::ok("/p.wasm", "text/plain", b"no such module".to_vec());
    missing.status = "404 Not Found";
    let manifest = Route::ok("/p.manifest.toml", "application/toml", MANIFEST);
    let bench = Bench::routed(vec![manifest, missing]);
    let run = install_at(&bench, &format!("{ORIGIN_URL}/p.wasm"));
    assert!(!run.succeeded, "installed anyway: {}", run.stderr);
    assert!(
        run.stderr.contains("404"),
        "status not named: {}",
        run.stderr
    );
    assert!(!installed_anything(&run.profile), "wrote files");
}

/// WASMURL.2, a guard that holds before and after: a destination the address
/// policy denies is refused before any request goes out, on the proxy route.
#[test]
fn a_private_address_is_refused_before_any_request() {
    let bench = Bench::routed(vec![]);
    let run = install_at(&bench, "http://10.0.0.5/p.wasm");
    assert!(!run.succeeded, "installed anyway: {}", run.stderr);
    assert!(bench.requests().is_empty(), "a request was sent");
}

/// A manifest that redirects to the cloud metadata address is refused: no
/// request goes to that address, nothing is written, and the run fails.
#[test]
fn a_manifest_redirect_to_a_denied_address_is_refused() {
    let bench = Bench::with_handler(std::sync::Arc::new(|request: &str| {
        let line = request.lines().next().unwrap_or_default();
        if line.contains("/p.manifest.toml") {
            b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/p.manifest.toml\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        } else {
            common::bench::http_bytes_response("599 Unmapped", None, b"")
        }
    }));
    let run = install_at(&bench, &format!("{ORIGIN_URL}/p.wasm"));
    assert!(!run.succeeded, "installed anyway: {}", run.stderr);
    let denied: Vec<String> = bench
        .requests()
        .into_iter()
        .filter(|line| line.contains("169.254.169.254"))
        .collect();
    assert!(
        denied.is_empty(),
        "the denied address was requested: {denied:?}"
    );
    assert!(
        bench
            .requests()
            .iter()
            .any(|line| line.contains("/p.manifest.toml")),
        "the manifest was not asked for"
    );
    assert!(
        run.stderr.contains("SSRF"),
        "not an address refusal: {}",
        run.stderr
    );
    assert!(!installed_anything(&run.profile), "wrote files");
}

/// A URL with no `.wasm` ending and a query: the module address gets `.wasm`
/// before the query, the manifest address `.manifest.toml`, both keep the
/// query, and the provider is installed.
#[test]
fn the_suffix_goes_before_the_query_and_both_addresses_keep_it() {
    let module = Route::ok("/p.wasm", "application/wasm", b"\0asm\x01\0\0\0".to_vec());
    let manifest = Route::ok("/p.manifest.toml", "application/toml", MANIFEST);
    let bench = Bench::routed(vec![manifest, module]);
    let run = install_at(&bench, &format!("{ORIGIN_URL}/p?token=1"));
    assert!(run.succeeded, "the install failed: {}", run.stderr);
    let seen = bench.requests().join("\n");
    assert!(seen.contains("/p.manifest.toml?token=1"), "{seen}");
    assert!(seen.contains("/p.wasm?token=1"), "{seen}");
    assert!(installed_anything(&run.profile), "nothing was installed");
}
