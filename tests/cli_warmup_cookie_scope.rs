// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! `nab fetch --warmup-url` sends a cookie only to the page's own origin
//! (MIK-11494).
//!
//! A throwaway Chromium profile is seeded under a private home (plaintext
//! values, so no Keychain is touched); the page and the warm-up are `http://`
//! URLs on IP literals fetched through the local bench proxy, which records
//! every request it receives. The page is on [`ORIGIN_HOST`], the other
//! origin is [`OTHER_HOST`].

mod common;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::bench::{Bench, ORIGIN_HOST, PROXY_ENV_VARS, http_bytes_response};
use common::nab_in;
use tempfile::TempDir;

/// Another origin than the page's: another IP literal.
const OTHER_HOST: &str = "93.184.216.35";
const PAGE_SECRET: &str = "PAGE-S3CRET-11494";
const WARM_SECRET: &str = "WARM-S3CRET-11494";

/// One seeded cookie `sid`: its host, value and path.
struct Seed {
    host: &'static str,
    value: &'static str,
    path: &'static str,
}

fn chrome_cookie_db(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    let root = home.join("Library/Application Support/Google/Chrome");
    #[cfg(not(target_os = "macos"))]
    let root = home.join(".config/google-chrome");
    root.join("Default/Cookies")
}

/// Seed a Chromium `Cookies` database with the `sqlite3` CLI.
fn seed_chrome_profile(home: &Path, seeds: &[Seed]) {
    let db = chrome_cookie_db(home);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let mut sql = String::from(
        "CREATE TABLE meta (key TEXT, value TEXT);\
         INSERT INTO meta VALUES ('version', '24');\
         CREATE TABLE cookies (creation_utc INTEGER, host_key TEXT, \
           top_frame_site_key TEXT DEFAULT '', name TEXT, value TEXT, \
           encrypted_value BLOB DEFAULT x'', path TEXT, expires_utc INTEGER, \
           is_secure INTEGER, is_httponly INTEGER, samesite INTEGER DEFAULT -1);",
    );
    for seed in seeds {
        let _ = write!(
            sql,
            "INSERT INTO cookies (creation_utc, host_key, name, value, path, \
               expires_utc, is_secure, is_httponly) \
             VALUES (1, '{}', 'sid', '{}', '{}', 0, 0, 0);",
            seed.host, seed.value, seed.path
        );
    }
    let status = StdCommand::new("sqlite3")
        .arg(&db)
        .arg(sql)
        .status()
        .expect("the sqlite3 CLI is required by this test");
    assert!(status.success(), "seeding the Chromium profile failed");
}

/// What a run recorded: every request the bench received, as sent.
struct Run {
    requests: Vec<String>,
}

impl Run {
    /// The requests whose request line names `path` on `host`.
    fn to(&self, host: &str, path: &str) -> Vec<&String> {
        let wanted = format!("http://{host}{path} ");
        self.requests
            .iter()
            .filter(|request| request.lines().next().is_some_and(|l| l.contains(&wanted)))
            .collect()
    }

    /// The one request to `host` + `path`, which must exist exactly once.
    fn only(&self, host: &str, path: &str) -> &String {
        let found = self.to(host, path);
        assert_eq!(found.len(), 1, "{path}: {:?}", self.requests);
        found[0]
    }
}

/// `nab fetch --cookies <cookies> --warmup-url <warmup> <extra> <page>` through
/// a bench that records each request (and answers `/redir` with a 302 to
/// `/next`). Fails unless exactly `expected` requests arrived.
fn run(
    seeds: &[Seed],
    cookies: &str,
    extra: &[&str],
    page: &str,
    warmup: &str,
    expected: usize,
) -> Run {
    let profile = TempDir::new().unwrap();
    seed_chrome_profile(profile.path(), seeds);
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let record = Arc::clone(&seen);
    let bench = Bench::with_handler(Arc::new(move |request: &str| {
        record.lock().unwrap().push(request.to_owned());
        if request.contains("/redir ") {
            b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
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
        .args(["fetch", "--cookies", cookies, "--proxy", &bench.url()])
        .args(["--warmup-url", warmup])
        .args(extra)
        .arg(page)
        .timeout(Duration::from_secs(150))
        .assert()
        .success();
    bench
        .settle(expected, Duration::from_secs(90))
        .expect("the destination received exactly the expected requests");
    Run {
        requests: seen.lock().unwrap().clone(),
    }
}

fn page_url(path: &str) -> String {
    format!("http://{ORIGIN_HOST}{path}")
}

fn warmup_url(host: &str, path: &str) -> String {
    format!("http://{host}{path}")
}

/// Whether the parsed `Cookie` header of `request` carries the pair
/// `name=value` (the value compared as sent, case included).
fn has_cookie(request: &str, name: &str, value: &str) -> bool {
    request
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(header, _)| header.trim().eq_ignore_ascii_case("cookie"))
        .flat_map(|(_, pairs)| pairs.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .any(|(n, v)| n == name && v == value)
}

fn has(request: &str, secret: &str) -> bool {
    has_cookie(request, "sid", secret)
}

/// Whether `request` carries a header named `name` (any case) whose value
/// contains `needle`.
fn has_header(request: &str, name: &str, needle: &str) -> bool {
    request
        .lines()
        .filter_map(|line| line.split_once(':'))
        .any(|(header, value)| header.trim().eq_ignore_ascii_case(name) && value.contains(needle))
}

/// A warm-up on another origin carries neither the page origin's cookie nor
/// its own origin's: a cookie goes only to the page's own origin. The page
/// still gets its own.
#[test]
fn a_warmup_on_another_origin_carries_no_browser_cookie() {
    let seeds = [
        Seed {
            host: ORIGIN_HOST,
            value: PAGE_SECRET,
            path: "/",
        },
        Seed {
            host: OTHER_HOST,
            value: WARM_SECRET,
            path: "/",
        },
    ];
    let run = run(
        &seeds,
        "chrome",
        &[],
        &page_url("/page"),
        &warmup_url(OTHER_HOST, "/warm"),
        2,
    );

    let warmup = run.only(OTHER_HOST, "/warm");
    assert!(
        !has(warmup, PAGE_SECRET),
        "the page's cookie reached the warm-up: {warmup}"
    );
    assert!(
        !has(warmup, WARM_SECRET),
        "the warm-up imported its own cookie: {warmup}"
    );
    let page = run.only(ORIGIN_HOST, "/page");
    assert!(
        has(page, PAGE_SECRET),
        "the page lost its own cookie: {page}"
    );
}

/// A `Cookie` typed with `--add-header` is a cookie too: the warm-up on
/// another origin does not get it, and the page keeps it. (Browser cookies are
/// off here, so only the typed header can be on the wire.)
#[test]
fn a_warmup_on_another_origin_drops_a_typed_cookie_header() {
    let run = run(
        &[],
        "none",
        &["--add-header", "Cookie: typed=1"],
        &page_url("/page"),
        &warmup_url(OTHER_HOST, "/warm"),
        2,
    );

    let warmup = run.only(OTHER_HOST, "/warm");
    assert!(
        !has_cookie(warmup, "typed", "1"),
        "the typed cookie reached the warm-up: {warmup}"
    );
    let page = run.only(ORIGIN_HOST, "/page");
    assert!(
        has_cookie(page, "typed", "1"),
        "the page lost its typed cookie: {page}"
    );
}

/// Control (passes on the base): on the page's own origin the typed header
/// stays on the warm-up, as it does on the main request.
#[test]
fn a_warmup_on_the_page_origin_keeps_a_typed_cookie_header() {
    let run = run(
        &[],
        "none",
        &["--add-header", "Cookie: typed=1"],
        &page_url("/page"),
        &warmup_url(ORIGIN_HOST, "/warm"),
        2,
    );

    let warmup = run.only(ORIGIN_HOST, "/warm");
    assert!(
        has_cookie(warmup, "typed", "1"),
        "the warm-up lost the typed cookie: {warmup}"
    );
}

/// On the page's own origin the cookies are judged for the WARM-UP url: a
/// cookie scoped to `/a` goes with a warm-up under `/a` and not with one under
/// `/b`, whatever the page's own path is.
#[test]
fn a_warmup_on_the_page_origin_is_judged_for_its_own_path() {
    let seeds = [Seed {
        host: ORIGIN_HOST,
        value: PAGE_SECRET,
        path: "/a",
    }];
    // Page inside the cookie's path, warm-up outside it: not sent to the warm-up.
    let outside = run(
        &seeds,
        "chrome",
        &[],
        &page_url("/a/x"),
        &warmup_url(ORIGIN_HOST, "/b/warm"),
        2,
    );
    let warmup = outside.only(ORIGIN_HOST, "/b/warm");
    assert!(!has(warmup, PAGE_SECRET), "sent outside its path: {warmup}");
    let page = outside.only(ORIGIN_HOST, "/a/x");
    assert!(has(page, PAGE_SECRET), "the page lost its cookie: {page}");

    // Page outside the cookie's path, warm-up inside it: sent to the warm-up
    // (so the page's own, empty lookup is not what decides).
    let inside = run(
        &seeds,
        "chrome",
        &[],
        &page_url("/b/x"),
        &warmup_url(ORIGIN_HOST, "/a/warm"),
        2,
    );
    let warmup = inside.only(ORIGIN_HOST, "/a/warm");
    assert!(
        has(warmup, PAGE_SECRET),
        "not sent inside its path: {warmup}"
    );
}

/// `--no-redirect` holds for the warm-up too: its 302 is not followed. The
/// bench sees exactly the warm-up and the page (a skipped warm-up would be one
/// request short, a followed redirect one too many).
#[test]
fn a_warmup_does_not_follow_a_redirect_under_no_redirect() {
    let run = run(
        &[],
        "none",
        &["--no-redirect"],
        &page_url("/page"),
        &warmup_url(OTHER_HOST, "/redir"),
        2,
    );

    assert_eq!(run.to(OTHER_HOST, "/redir").len(), 1, "{:?}", run.requests);
    assert!(
        run.to(OTHER_HOST, "/next").is_empty(),
        "the warm-up's redirect was followed: {:?}",
        run.requests
    );
    assert_eq!(run.to(ORIGIN_HOST, "/page").len(), 1, "{:?}", run.requests);
}

/// Control (passes on the base): without `--no-redirect` the same fixture's
/// redirect IS followed, so the test above cannot pass by a missing warm-up.
#[test]
fn a_warmup_follows_a_redirect_without_no_redirect() {
    let run = run(
        &[],
        "none",
        &[],
        &page_url("/page"),
        &warmup_url(OTHER_HOST, "/redir"),
        3,
    );

    assert_eq!(run.to(OTHER_HOST, "/next").len(), 1, "{:?}", run.requests);
}

/// Control (passes on the base): the warm-up request is held to the same
/// address policy as the main request. A loopback warm-up is refused before
/// anything is sent; the page is still fetched.
#[test]
fn a_warmup_to_a_denied_address_sends_nothing() {
    let run = run(
        &[],
        "none",
        &[],
        &page_url("/page"),
        "http://127.0.0.1:9/warm",
        1,
    );

    assert_eq!(run.to(ORIGIN_HOST, "/page").len(), 1, "{:?}", run.requests);
    assert!(
        run.requests
            .iter()
            .all(|request| !request.contains("127.0.0.1")),
        "the denied address was requested: {:?}",
        run.requests
    );
}

/// The caller's other credential headers follow the same rule as the cookies:
/// a typed `Authorization` meant for the page does not reach a warm-up on
/// another origin (the checked chain sends none of the caller's headers to a hop
/// that leaves the origin), and the page keeps it.
#[test]
fn a_warmup_on_another_origin_drops_a_typed_authorization_header() {
    let run = run(
        &[],
        "none",
        &["--add-header", "Authorization: Bearer typed-token-11494"],
        &page_url("/page"),
        &warmup_url(OTHER_HOST, "/warm"),
        2,
    );

    let warmup = run.only(OTHER_HOST, "/warm");
    assert!(
        !has_header(warmup, "authorization", "typed-token-11494"),
        "the typed Authorization reached the warm-up: {warmup}"
    );
    let page = run.only(ORIGIN_HOST, "/page");
    assert!(
        has_header(page, "authorization", "typed-token-11494"),
        "the page lost its Authorization: {page}"
    );
}

/// Control (passes on the base): on the page's own origin the typed header
/// stays on the warm-up.
#[test]
fn a_warmup_on_the_page_origin_keeps_a_typed_authorization_header() {
    let run = run(
        &[],
        "none",
        &["--add-header", "Authorization: Bearer typed-token-11494"],
        &page_url("/page"),
        &warmup_url(ORIGIN_HOST, "/warm"),
        2,
    );

    let warmup = run.only(ORIGIN_HOST, "/warm");
    assert!(
        has_header(warmup, "authorization", "typed-token-11494"),
        "the warm-up lost the typed Authorization: {warmup}"
    );
}
