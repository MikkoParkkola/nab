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

/// The cache file an older nab wrote is not read: an older list must not
/// override the bundled one.
#[test]
fn an_old_version_cache_is_ignored() {
    let profile = tempfile::tempdir().expect("profile dir");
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
    let output = fingerprint(profile.path(), &proxy, "12");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("Chrome/1.0.0.0"), "{stdout}");
    assert!(!stdout.contains("Firefox/1.0"), "{stdout}");
    assert_eq!(connections(&listener), 0);
}
