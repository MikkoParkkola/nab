//! MIK-11441 step 1b-2: a browser cookie is looked up only for the origin the
//! user asked for, and sent only where its scope allows. A page, a server or a
//! playlist that names another origin gets no lookup and no cookie.
//!
//! `nab spa` and `nab context` run end to end against the local bench proxy
//! (hosts are IP literals, no DNS). A throwaway Chromium profile is seeded under
//! a private home with plaintext values, so no Keychain is touched. A `sqlite3`
//! shim first on the child's PATH logs every query before running the real
//! binary, so "never looked up" is asserted on the lookup itself, not only on
//! what was sent.

#![cfg(unix)]

mod common;

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Output};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::bench::{Bench, ORIGIN_HOST, PROXY_ENV_VARS, http_bytes_response};
use common::nab_in;
use tempfile::TempDir;

/// A second public address: the origin a page names but the user did not ask for.
const FOREIGN_HOST: &str = "93.184.216.35";

/// One seeded cookie row: name, value, host key, path.
type Cookie = (&'static str, &'static str, &'static str, &'static str);

/// A cookie of the asked origin, valid for every path.
const ASKED_SID: Cookie = ("sid", "asked-secret-11441", ORIGIN_HOST, "/");
/// A cookie of the asked origin, valid under `/api` only.
const ASKED_API: Cookie = ("api", "asked-api-11441", ORIGIN_HOST, "/api");
/// A cookie of the foreign origin: it exists, so a lookup for it would find it.
const FOREIGN_SID: Cookie = ("fsid", "foreign-secret-11441", FOREIGN_HOST, "/");

fn chrome_cookie_db(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    let root = home.join("Library/Application Support/Google/Chrome");
    #[cfg(not(target_os = "macos"))]
    let root = home.join(".config/google-chrome");
    root.join("Default/Cookies")
}

/// Seed a Chromium `Cookies` database with the `sqlite3` CLI.
fn seed_chrome(home: &Path, cookies: &[Cookie]) {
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
    for (n, (name, value, host_key, path)) in cookies.iter().enumerate() {
        sql.push_str(&format!(
            "INSERT INTO cookies (creation_utc, host_key, name, value, path, \
             expires_utc, is_secure, is_httponly) \
             VALUES ({}, '{host_key}', '{name}', '{value}', '{path}', 0, 0, 0);",
            n + 1
        ));
    }
    let status = StdCommand::new("sqlite3")
        .arg(&db)
        .arg(sql)
        .status()
        .expect("the sqlite3 CLI is required by this test");
    assert!(status.success(), "seeding the Chromium profile failed");
}

/// The real `sqlite3`, found on the test process's own PATH.
fn real_sqlite3() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("sqlite3"))
        .find(|path| path.is_file())
        .expect("the sqlite3 CLI is required by this test")
}

/// A `sqlite3` shim that logs each call's arguments, then runs the real one.
struct SqliteLog {
    dir: TempDir,
}

impl SqliteLog {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> '{}/queries.log'\nexec '{}' \"$@\"\n",
            dir.path().display(),
            real_sqlite3().display()
        );
        let path = dir.path().join("sqlite3");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    /// The shim directory first, then the caller's PATH.
    fn path(&self) -> OsString {
        let mut path = OsString::from(self.dir.path());
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        path
    }

    /// Every logged query, lower-cased, one per line.
    fn queries(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("queries.log"))
            .unwrap_or_default()
            .to_ascii_lowercase()
    }
}

/// One request the bench received.
#[derive(Clone, Debug)]
struct Seen {
    host: String,
    target: String,
    cookie: String,
}

/// The bench plus its record of every request, by destination.
struct Site {
    bench: Bench,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Site {
    /// `answer(host, target)` returns the full HTTP response for one request.
    fn new(answer: impl Fn(&str, &str) -> Vec<u8> + Send + Sync + 'static) -> Self {
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let record = Arc::clone(&seen);
        let bench = Bench::with_handler(Arc::new(move |request: &str| {
            let lower = request.to_ascii_lowercase();
            let header = |name: &str| {
                lower
                    .lines()
                    .find_map(|line| line.strip_prefix(name))
                    .map(|value| value.trim().to_owned())
                    .unwrap_or_default()
            };
            let target = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or_default();
            // The proxy sees the absolute form; keep the path and query.
            let path = target
                .strip_prefix("http://")
                .map_or(target, |rest| rest.find('/').map_or("/", |i| &rest[i..]));
            let host = header("host:");
            let host = host.split(':').next().unwrap_or_default().to_owned();
            record.lock().unwrap().push(Seen {
                host: host.clone(),
                target: path.to_owned(),
                cookie: header("cookie:"),
            });
            answer(&host, path)
        }));
        Self { bench, seen }
    }

    /// The requests that reached `host`.
    fn at(&self, host: &str) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.host == host)
            .cloned()
            .collect()
    }
}

fn html(body: &str) -> Vec<u8> {
    http_bytes_response("200 OK", Some("text/html; charset=utf-8"), body.as_bytes())
}

fn json(body: &str) -> Vec<u8> {
    http_bytes_response("200 OK", Some("application/json"), body.as_bytes())
}

fn redirect(location: &str) -> Vec<u8> {
    format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .into_bytes()
}

/// Run `nab <command> --cookies chrome <extra> <url>` over a profile seeded
/// with `cookies`, through `site`'s proxy, with the sqlite3 log on PATH.
fn run(
    command: &str,
    cookies: &[Cookie],
    site: &Site,
    extra: &[&str],
    url: &str,
) -> (Output, SqliteLog) {
    let profile = TempDir::new().unwrap();
    seed_chrome(profile.path(), cookies);
    let log = SqliteLog::new();
    let mut child = nab_in(&profile);
    for var in PROXY_ENV_VARS {
        child.env_remove(var);
    }
    let output = child
        .env("HTTP_PROXY", site.bench.url())
        .env("NAB_KEYCHAIN_INTERACTION", "never")
        .env("PATH", log.path())
        .arg(command)
        .args(["--cookies", "chrome"])
        .args(extra)
        .arg(url)
        .timeout(Duration::from_secs(120))
        .output()
        .expect("run nab");
    (output, log)
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

// ─── spa: endpoints the page names ───────────────────────────────────────────

/// A page of the asked origin that names an API endpoint on another origin.
/// The asked origin's cookie is looked up (and sent to the page), the foreign
/// origin's never: no lookup, and no cookie on the request the page caused.
/// RED on the 1b-1 head: the page's header is reused for the endpoint, so the
/// foreign endpoint receives `sid=...`.
#[test]
fn spa_sends_no_cookie_to_an_endpoint_on_another_origin() {
    let page = format!(
        r#"<html><body><script>fetch("http://{FOREIGN_HOST}/api/data")</script></body></html>"#
    );
    let site = Site::new(move |host, _| {
        if host == FOREIGN_HOST {
            json(r#"{"items":[1,2,3]}"#)
        } else {
            html(&page)
        }
    });
    let (output, log) = run(
        "spa",
        &[ASKED_SID, FOREIGN_SID],
        &site,
        &["--wait", "100"],
        &format!("http://{ORIGIN_HOST}/page"),
    );
    assert!(output.status.success(), "{}", stderr(&output));

    let asked = site.at(ORIGIN_HOST);
    assert_eq!(asked.len(), 1, "the page was requested once: {asked:?}");
    assert!(
        asked[0].cookie.contains("sid=asked-secret-11441"),
        "the asked origin gets its cookie: {:?}",
        asked[0]
    );
    let foreign = site.at(FOREIGN_HOST);
    assert_eq!(foreign.len(), 1, "the endpoint was requested: {foreign:?}");
    assert_eq!(
        foreign[0].cookie, "",
        "the foreign endpoint received a cookie"
    );
    let queries = log.queries();
    assert!(
        queries.contains(ORIGIN_HOST),
        "the asked origin is looked up"
    );
    assert!(
        !queries.contains(FOREIGN_HOST),
        "the foreign origin was looked up: {queries}"
    );
}

/// A path-scoped cookie goes to an endpoint of the asked origin under its
/// path, and not to one outside it. One page per run (the command stops at the
/// first endpoint that answers).
/// RED on the 1b-1 head (first half): the page carried no cookie (none is
/// eligible for `/page`), and the endpoints reuse the page's header, so the
/// `/api` endpoint receives nothing.
#[test]
fn spa_sends_a_path_scoped_cookie_only_to_endpoints_under_its_path() {
    for (endpoint, expect_cookie) in [("/api/data", true), ("/other/data", false)] {
        let page = format!(r#"<html><body><script>fetch("{endpoint}")</script></body></html>"#);
        let site = Site::new(move |_, target| {
            if target.starts_with("/page") {
                html(&page)
            } else {
                json(r#"{"items":[1]}"#)
            }
        });
        let (output, _log) = run(
            "spa",
            &[ASKED_API],
            &site,
            &["--wait", "100"],
            &format!("http://{ORIGIN_HOST}/page"),
        );
        assert!(output.status.success(), "{endpoint}: {}", stderr(&output));
        let seen = site.at(ORIGIN_HOST);
        let hit = seen
            .iter()
            .find(|seen| seen.target == endpoint)
            .unwrap_or_else(|| panic!("{endpoint} was not requested: {seen:?}"));
        assert_eq!(
            hit.cookie.contains("api=asked-api-11441"),
            expect_cookie,
            "{endpoint}: {hit:?}"
        );
    }
}

/// A script on the page builds a URL of another origin and fetches it through
/// the JavaScript bridge. That request carries no cookie of the asked origin.
/// RED on the 1b-1 head: the bridge sends the page's header to every host.
#[test]
fn spa_js_bridge_sends_no_cookie_to_another_origin() {
    let page = format!(
        r#"<html><body><script>var u = ["http://", "{FOREIGN_HOST}", "/api/x"].join(""); fetch(u);</script></body></html>"#
    );
    let site = Site::new(move |host, _| {
        if host == FOREIGN_HOST {
            json(r#"{"ok":true}"#)
        } else {
            html(&page)
        }
    });
    let (output, log) = run(
        "spa",
        &[ASKED_SID, FOREIGN_SID],
        &site,
        &["--wait", "100", "--console"],
        &format!("http://{ORIGIN_HOST}/page"),
    );
    assert!(output.status.success(), "{}", stderr(&output));

    let foreign = site.at(FOREIGN_HOST);
    assert!(!foreign.is_empty(), "the bridge fetch did not arrive");
    for request in &foreign {
        assert_eq!(request.cookie, "", "the foreign request carried a cookie");
    }
    assert!(
        !log.queries().contains(FOREIGN_HOST),
        "the foreign origin was looked up"
    );
}
