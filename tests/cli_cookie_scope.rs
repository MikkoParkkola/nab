//! A Secure browser cookie is never sent over plain http (MIK-11441).
//!
//! A throwaway Chromium profile is seeded under a private home with one
//! Secure cookie (plaintext value, so no Keychain is touched); `nab fetch
//! --cookies chrome` then fetches an `http://` URL through the local bench
//! proxy, which records every request it receives.

#![allow(deprecated)] // cargo_bin deprecation: replacement not yet stable

mod common;

use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::bench::{Bench, ORIGIN_HOST, PROXY_ENV_VARS, http_bytes_response};
use common::nab_in;
use tempfile::TempDir;

const SECRET: &str = "S3CRET-11441";

/// Where the platform keeps the Chrome profile's `Cookies` file under `home`.
fn chrome_cookie_db(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    let root = home.join("Library/Application Support/Google/Chrome");
    #[cfg(not(target_os = "macos"))]
    let root = home.join(".config/google-chrome");
    root.join("Default/Cookies")
}

/// Seed a Chromium `Cookies` database with the `sqlite3` CLI: one plaintext
/// cookie for [`ORIGIN_HOST`], Secure when `secure` is true.
fn seed_chrome_profile(home: &Path, secure: bool) {
    let db = chrome_cookie_db(home);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let sql = format!(
        "CREATE TABLE meta (key TEXT, value TEXT);\
         INSERT INTO meta VALUES ('version', '24');\
         CREATE TABLE cookies (creation_utc INTEGER, host_key TEXT, \
           top_frame_site_key TEXT DEFAULT '', name TEXT, value TEXT, \
           encrypted_value BLOB DEFAULT x'', path TEXT, expires_utc INTEGER, \
           is_secure INTEGER, is_httponly INTEGER, samesite INTEGER DEFAULT -1);\
         INSERT INTO cookies (creation_utc, host_key, name, value, path, \
           expires_utc, is_secure, is_httponly) \
         VALUES (1, '{ORIGIN_HOST}', 'sid', '{SECRET}', '/', 0, {}, 0);",
        u8::from(secure)
    );
    let status = StdCommand::new("sqlite3")
        .arg(&db)
        .arg(sql)
        .status()
        .expect("the sqlite3 CLI is required by this test");
    assert!(status.success(), "seeding the Chromium profile failed");
}

/// Fetch `http://ORIGIN_HOST/` with `--cookies chrome` through a bench that
/// records each request; returns the recorded request texts.
fn fetch_over_http(secure: bool) -> Vec<String> {
    let profile = TempDir::new().unwrap();
    seed_chrome_profile(profile.path(), secure);
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let record = Arc::clone(&seen);
    let bench = Bench::with_handler(Arc::new(move |request: &str| {
        record.lock().unwrap().push(request.to_owned());
        http_bytes_response(
            "200 OK",
            Some("text/html; charset=utf-8"),
            b"<html><body><h1>ok</h1></body></html>",
        )
    }));
    let mut command = nab_in(&profile);
    for var in PROXY_ENV_VARS {
        command.env_remove(var);
    }
    command
        .env("NAB_KEYCHAIN_INTERACTION", "never")
        .args(["fetch", "--cookies", "chrome", "--proxy", &bench.url()])
        .arg(format!("http://{ORIGIN_HOST}/"))
        .timeout(Duration::from_secs(150))
        .assert()
        .success();
    bench
        .wait_for_requests(1, Duration::from_secs(90))
        .expect("the destination received the request");
    let requests = seen.lock().unwrap().clone();
    requests
}

/// The request reached the destination, and it carried no Cookie header with
/// the Secure cookie's value.
#[test]
fn a_secure_browser_cookie_is_not_sent_over_http() {
    let requests = fetch_over_http(true);
    assert_eq!(requests.len(), 1, "{requests:?}");
    let head = requests[0].to_ascii_lowercase();
    assert!(!head.contains(&SECRET.to_ascii_lowercase()), "{head}");
}

/// The same row without the Secure flag is sent over http (the cookie really
/// is read from the seeded profile, so the test above cannot pass by finding
/// nothing).
#[test]
fn the_same_cookie_without_secure_is_sent_over_http() {
    let requests = fetch_over_http(false);
    assert_eq!(requests.len(), 1, "{requests:?}");
    let head = requests[0].to_ascii_lowercase();
    assert!(
        head.contains(&format!("sid={}", SECRET.to_ascii_lowercase())),
        "{head}"
    );
}
