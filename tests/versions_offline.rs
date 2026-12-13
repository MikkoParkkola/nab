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

/// A fresh profile (no version cache) builds its first browser profile with no
/// request to anyone: not to the proxy the user chose, and so not around it.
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
    assert!(
        stdout.contains("Chrome/159.") || stdout.contains("Chrome/158."),
        "no bundled Chrome profile among 80: {stdout}"
    );
    assert!(!stdout.contains("Chrome/1.0.0.0"), "{stdout}");
    assert!(!stdout.contains("Firefox/1.0"), "{stdout}");
    assert_eq!(connections(&listener), 0);
}

/// The limit of the listener test above: it only sees traffic that goes through
/// the proxy variables, so a direct connection would not show up there. This
/// pin is the proof that no egress path remains in the fingerprint module: it
/// fails if the module names a version service or builds an HTTP client. It
/// reads source, so it proves the code is absent, not what the binary does.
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
