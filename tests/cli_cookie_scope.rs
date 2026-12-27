// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Browser cookies are sent only where their scope allows (MIK-11441).
//!
//! A throwaway Chromium profile is seeded under a private home (plaintext
//! values, so no Keychain is touched); `nab fetch --cookies chrome` then
//! fetches an `http://` URL through the local bench proxy, which records every
//! request it receives. Hosts are IP literals: no DNS is involved.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::bench::{Bench, ORIGIN_HOST, PROXY_ENV_VARS, http_bytes_response};
use common::nab_in;
use tempfile::TempDir;

const SECRET: &str = "S3CRET-11441";
/// A Chromium `expires_utc` far in the future (microseconds since 1601).
const FUTURE: &str = "20000000000000000";

/// One seeded cookie row; the strings go into SQL as they are.
struct Row {
    path: &'static str,
    expires_utc: &'static str,
    is_secure: &'static str,
    top_frame_site_key: &'static str,
}

impl Row {
    const fn plain() -> Self {
        Self {
            path: "/",
            expires_utc: "0",
            is_secure: "0",
            top_frame_site_key: "",
        }
    }
}

/// Where the platform keeps the Chrome profile's `Cookies` file under `home`.
fn chrome_cookie_db(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    let root = home.join("Library/Application Support/Google/Chrome");
    #[cfg(not(target_os = "macos"))]
    let root = home.join(".config/google-chrome");
    root.join("Default/Cookies")
}

/// Seed a Chromium `Cookies` database with the `sqlite3` CLI: one plaintext
/// cookie `sid` for [`ORIGIN_HOST`].
fn seed_chrome_profile(home: &Path, row: &Row) {
    let db = chrome_cookie_db(home);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let sql = format!(
        "CREATE TABLE meta (key TEXT, value TEXT);\
         INSERT INTO meta VALUES ('version', '24');\
         CREATE TABLE cookies (creation_utc INTEGER, host_key TEXT, \
           top_frame_site_key TEXT DEFAULT '', name TEXT, value TEXT, \
           encrypted_value BLOB DEFAULT x'', path TEXT, expires_utc INTEGER, \
           is_secure INTEGER, is_httponly INTEGER, samesite INTEGER DEFAULT -1);\
         INSERT INTO cookies (creation_utc, host_key, top_frame_site_key, name, \
           value, path, expires_utc, is_secure, is_httponly) \
         VALUES (1, '{ORIGIN_HOST}', '{}', 'sid', '{SECRET}', '{}', {}, {}, 0);",
        row.top_frame_site_key, row.path, row.expires_utc, row.is_secure
    );
    let status = StdCommand::new("sqlite3")
        .arg(&db)
        .arg(sql)
        .status()
        .expect("the sqlite3 CLI is required by this test");
    assert!(status.success(), "seeding the Chromium profile failed");
}

/// Fetch `http://ORIGIN_HOST<path>` with `--cookies chrome` through a bench
/// that records each request; returns the lower-cased request texts. The
/// destination must have received the request.
fn fetch_over_http(row: &Row, path: &str, sqlite_rc: Option<&str>) -> Vec<String> {
    let profile = TempDir::new().unwrap();
    seed_chrome_profile(profile.path(), row);
    // The profile is the child's HOME, where the sqlite3 CLI reads ~/.sqliterc.
    if let Some(rc) = sqlite_rc {
        std::fs::write(profile.path().join(".sqliterc"), rc).unwrap();
    }
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let record = Arc::clone(&seen);
    let bench = Bench::with_handler(Arc::new(move |request: &str| {
        record.lock().unwrap().push(request.to_ascii_lowercase());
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
        .arg(format!("http://{ORIGIN_HOST}{path}"))
        .timeout(Duration::from_secs(150))
        .assert()
        .success();
    bench
        .wait_for_requests(1, Duration::from_secs(90))
        .expect("the destination received the request");
    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "{requests:?}");
    requests
}

fn sends_cookie(row: &Row, path: &str) -> bool {
    let request = fetch_over_http(row, path, None).remove(0);
    request.contains(&format!("sid={}", SECRET.to_ascii_lowercase()))
}

/// Same, with the user's sqlite3 startup file turning column headers on.
fn sends_cookie_with_headers_on(row: &Row) -> bool {
    let request = fetch_over_http(row, "/", Some(".headers on\n.mode column\n")).remove(0);
    request.contains(&format!("sid={}", SECRET.to_ascii_lowercase()))
}

/// A Secure cookie is not sent over http; the same row without Secure is (so
/// the test cannot pass by finding nothing).
#[test]
fn a_secure_browser_cookie_is_not_sent_over_http() {
    let secure = Row {
        is_secure: "1",
        ..Row::plain()
    };
    assert!(!sends_cookie(&secure, "/"));
}

#[test]
fn the_same_cookie_without_secure_is_sent_over_http() {
    assert!(sends_cookie(&Row::plain(), "/"));
}

#[test]
fn a_path_scoped_cookie_is_sent_only_under_its_path() {
    let scoped = Row {
        path: "/a",
        ..Row::plain()
    };
    assert!(sends_cookie(&scoped, "/a/x"), "sent under its own path");
    assert!(!sends_cookie(&scoped, "/b/x"), "sent under another path");
}

#[test]
fn an_expired_cookie_is_not_sent_and_a_live_one_is() {
    let expired = Row {
        expires_utc: "1",
        ..Row::plain()
    };
    let live = Row {
        expires_utc: FUTURE,
        ..Row::plain()
    };
    assert!(sends_cookie(&live, "/"), "a live cookie is sent");
    assert!(!sends_cookie(&expired, "/"), "an expired cookie is sent");
}

#[test]
fn a_partitioned_cookie_is_not_sent() {
    let partitioned = Row {
        top_frame_site_key: "https://other.example",
        ..Row::plain()
    };
    assert!(!sends_cookie(&partitioned, "/"));
}

/// A `~/.sqliterc` with headers on must not make nab read the partition
/// column as absent (the probe answers with a header line then).
#[test]
fn a_partitioned_cookie_is_not_sent_when_sqlite_prints_headers() {
    let partitioned = Row {
        top_frame_site_key: "https://other.example",
        ..Row::plain()
    };
    assert!(!sends_cookie_with_headers_on(&partitioned));
    // And an ordinary cookie still goes, so the run is not failing closed.
    assert!(sends_cookie_with_headers_on(&Row::plain()));
}

#[test]
fn a_row_whose_scope_cannot_be_decoded_is_not_sent() {
    let bad_flag = Row {
        is_secure: "7",
        ..Row::plain()
    };
    let bad_expiry = Row {
        expires_utc: "'not-a-number'",
        ..Row::plain()
    };
    assert!(!sends_cookie(&bad_flag, "/"), "an unreadable Secure flag");
    assert!(!sends_cookie(&bad_expiry, "/"), "an unreadable expiry");
}

/// Fetch `/a/start`, which redirects to `/b/next` on the same host, with a
/// cookie seeded for `row`; returns both requests, lower-cased, in order.
fn fetch_across_a_same_origin_redirect(row: &Row) -> Vec<String> {
    let profile = TempDir::new().unwrap();
    seed_chrome_profile(profile.path(), row);
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let record = Arc::clone(&seen);
    let bench = Bench::with_handler(Arc::new(move |request: &str| {
        record.lock().unwrap().push(request.to_ascii_lowercase());
        if request.contains("/a/start ") {
            b"HTTP/1.1 302 Found\r\nLocation: /b/next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec()
        } else {
            http_bytes_response(
                "200 OK",
                Some("text/html; charset=utf-8"),
                b"<html><body><h1>ok</h1></body></html>",
            )
        }
    }));
    let mut command = nab_in(&profile);
    for var in PROXY_ENV_VARS {
        command.env_remove(var);
    }
    command
        .env("NAB_KEYCHAIN_INTERACTION", "never")
        .args(["fetch", "--cookies", "chrome", "--proxy", &bench.url()])
        .arg(format!("http://{ORIGIN_HOST}/a/start"))
        .timeout(Duration::from_secs(150))
        .assert()
        .success();
    bench
        .wait_for_requests(2, Duration::from_secs(90))
        .expect("both hops reached the destination");
    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "{requests:?}");
    requests
}

/// A cookie for `/a` goes with `/a/start` and not with the `/b/next` it
/// redirects to on the same host (MIK-11441 step 2).
#[test]
fn a_path_scoped_cookie_is_not_sent_to_another_path_after_a_redirect() {
    let scoped = Row {
        path: "/a",
        ..Row::plain()
    };
    let requests = fetch_across_a_same_origin_redirect(&scoped);
    let secret = format!("sid={}", SECRET.to_ascii_lowercase());
    assert!(requests[0].contains(&secret), "first hop: {}", requests[0]);
    assert!(
        !requests[1].contains(&secret),
        "second hop: {}",
        requests[1]
    );
}

/// The guard: a cookie for the root goes with both hops.
#[test]
fn a_root_cookie_goes_with_both_hops_of_a_same_origin_redirect() {
    let requests = fetch_across_a_same_origin_redirect(&Row::plain());
    let secret = format!("sid={}", SECRET.to_ascii_lowercase());
    assert!(
        requests.iter().all(|request| request.contains(&secret)),
        "{requests:?}"
    );
}
