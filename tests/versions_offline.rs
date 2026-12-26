// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! nab never contacts a browser-version service for the user (MIK-11367).
//!
//! The first profile a command builds used to refresh the browser-version
//! cache over two direct HTTPS requests that ignored `--proxy` and `--tor`.
//! The versions are bundled now, so a run makes no request at all.

#![cfg(unix)]

mod common;

use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};

const NAB: &str = env!("CARGO_BIN_EXE_nab");

const PROXY_VARS: [&str; 6] = [
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "https_proxy",
    "http_proxy",
    "all_proxy",
];

/// `nab fingerprint` in `profile`, with every proxy variable pointing at
/// `proxy`: anything the process sends outside nab's own requests lands there.
fn fingerprint(profile: &Path, proxy: &str, count: &str) -> std::process::Output {
    let mut command = Command::new(NAB);
    command
        .args(["fingerprint", "--count", count])
        .stdin(Stdio::null())
        .env_remove("NO_PROXY")
        .env_remove("no_proxy");
    common::use_profile(&mut command, profile);
    for var in PROXY_VARS {
        command.env(var, proxy);
    }
    command.output().expect("run nab")
}

fn counting_listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
    listener.set_nonblocking(true).expect("nonblocking");
    let proxy = format!("http://{}", listener.local_addr().expect("address"));
    (listener, proxy)
}

fn connections(listener: &TcpListener) -> usize {
    let mut seen = 0;
    while listener.accept().is_ok() {
        seen += 1;
    }
    seen
}

/// A proxy-traffic check: a fresh profile (no version cache) builds its first
/// browser profile and sends nothing to the proxy every proxy variable names.
/// It would catch the old refresh, which went through the environment proxy.
/// It proves nothing about a direct connection that ignores the proxy
/// variables; the source scan below covers the known implementation.
#[test]
fn a_fresh_profile_makes_no_version_request() {
    let profile = tempfile::tempdir().expect("profile dir");
    let (listener, proxy) = counting_listener();
    let output = fingerprint(profile.path(), &proxy, "3");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        connections(&listener),
        0,
        "nab contacted a version service: {output:?}"
    );
}

/// An older nab's cache file is not read: a list cached there (or edited by
/// hand) must not override the bundled one. The cache is valid and fresh, at
/// the path that nab's config directory resolves to in this profile, and the
/// run generates many profiles so a Chrome one is certain to appear.
#[test]
fn an_old_version_cache_is_ignored() {
    let profile = tempfile::tempdir().expect("profile dir");
    // Linux resolves the config directory from XDG_CONFIG_HOME (set to
    // `.config` here by `common::use_profile`); macOS ignores it.
    let dir = if cfg!(target_os = "macos") {
        profile.path().join("Library/Application Support/nab")
    } else {
        profile.path().join(".config/nab")
    };
    std::fs::create_dir_all(&dir).expect("create config dir");
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .expect("format time");
    std::fs::write(
        dir.join("versions.json"),
        format!(
            r#"{{"last_updated":"{now}","safari_last_checked":"{now}","chrome":[["1","1.0.0.0"]],"firefox":["1.0"],"safari":[["1","1"]]}}"#
        ),
    )
    .expect("write cache");
    let (listener, proxy) = counting_listener();
    let output = fingerprint(profile.path(), &proxy, "80");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let bundled = nab::fingerprint::autoupdate::BrowserVersions::default();
    let chrome_majors: Vec<&str> = bundled
        .chrome
        .iter()
        .map(|(major, _)| major.as_str())
        .collect();
    let firefox_majors: Vec<&str> = bundled
        .firefox
        .iter()
        .filter_map(|version| version.split('.').next())
        .collect();
    let seen_chrome = majors_after(&stdout, "Chrome/");
    let seen_firefox = majors_after(&stdout, "Firefox/");
    assert!(
        !seen_chrome.is_empty(),
        "no Chrome profile among 80: {stdout}"
    );
    for major in &seen_chrome {
        assert!(
            chrome_majors.contains(&major.as_str()),
            "Chrome {major} is not in the bundled list {chrome_majors:?}"
        );
    }
    assert!(
        !seen_firefox.is_empty(),
        "no Firefox profile among 80: {stdout}"
    );
    for major in &seen_firefox {
        assert!(
            firefox_majors.contains(&major.as_str()),
            "Firefox {major} is not in the bundled list {firefox_majors:?}"
        );
    }
    // Safari too: its profiles carry the bundled `Version/<n>`, never the seeded one.
    let seen_safari = versions_after(&stdout, "Version/");
    assert!(
        !seen_safari.is_empty(),
        "no Safari profile among 80: {stdout}"
    );
    for version in &seen_safari {
        assert!(
            bundled.safari.iter().any(|(bundled, _)| bundled == version),
            "Safari {version} is not in the bundled list {:?}",
            bundled.safari
        );
    }
    assert_eq!(connections(&listener), 0);
}

/// Each version (digits and dots) after `prefix` in `text`.
fn versions_after(text: &str, prefix: &str) -> Vec<String> {
    text.split(prefix)
        .skip(1)
        .map(|rest| {
            rest.chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect()
        })
        .collect()
}

/// The major version after each `prefix` (`Chrome/`, `Firefox/`) in `text`.
fn majors_after(text: &str, prefix: &str) -> Vec<String> {
    text.split(prefix)
        .skip(1)
        .map(|rest| rest.chars().take_while(char::is_ascii_digit).collect())
        .collect()
}

/// A source scan, not a network proof. The listener test only sees traffic that
/// uses the proxy variables, so this scan covers the known implementation: it
/// fails if the fingerprint module names a version host or builds an HTTP
/// client, the way the removed refresh did. It does not rule out some other
/// egress path written differently, and it says nothing about the built binary.
#[test]
fn the_fingerprint_module_has_no_network_code() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/fingerprint");
    let forbidden = [
        "versionhistory.googleapis",
        "product-details.mozilla",
        "blocking_builder",
        "reqwest_builder",
        "reqwest::Client",
        "reqwest::blocking",
        "ClientBuilder",
        "TcpStream",
        "std::net",
        "tokio::net",
        ".send()",
    ];
    let mut checked = 0;
    for entry in std::fs::read_dir(&dir).expect("read src/fingerprint") {
        let path = entry.expect("directory entry").path();
        if path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read source file");
        for needle in forbidden {
            // The pin itself lives outside src/fingerprint, so nothing here
            // may carry a forbidden token, comments included.
            assert!(
                !text.contains(needle),
                "{} mentions {needle}",
                path.display()
            );
        }
        checked += 1;
    }
    assert!(checked >= 3, "found only {checked} source files");
}
