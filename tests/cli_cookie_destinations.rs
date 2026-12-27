// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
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
use std::fmt::Write as _;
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
        write!(
            sql,
            "INSERT INTO cookies (creation_utc, host_key, name, value, path, \
             expires_utc, is_secure, is_httponly) \
             VALUES ({}, '{host_key}', '{name}', '{value}', '{path}', 0, 0, 0);",
            n + 1
        )
        .unwrap();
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
        common::write_executable(&path, &script);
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
    method: String,
    body: String,
    content_type: String,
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
            // The full authority (host and port): another port is another origin.
            let host = header("host:");
            record.lock().unwrap().push(Seen {
                host: host.clone(),
                target: path.to_owned(),
                cookie: header("cookie:"),
                method: request
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_owned(),
                body: request
                    .split_once("\r\n\r\n")
                    .map(|(_, body)| body.to_owned())
                    .unwrap_or_default(),
                content_type: header("content-type:"),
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
    let mut args = vec!["--cookies", "chrome"];
    args.extend_from_slice(extra);
    run_args(command, cookies, site, &args, url)
}

/// [`run`] with the whole argument list between the command and the URL, so a
/// run can leave `--cookies` out.
fn run_args(
    command: &str,
    cookies: &[Cookie],
    site: &Site,
    args: &[&str],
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
        .args(args)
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

/// A script on the page builds URLs and fetches them through the JavaScript
/// bridge: one on the asked origin (the cookie goes, a positive control) and
/// one on another origin (no cookie).
/// RED on the 1b-1 head: the bridge sends the page's header to every host.
#[test]
fn spa_js_bridge_sends_no_cookie_to_another_origin() {
    let page = format!(
        r#"<html><body><script>
        var same = ["http://", "{ORIGIN_HOST}", "/api/same"].join(""); fetch(same);
        var other = ["http://", "{FOREIGN_HOST}", "/api/x"].join(""); fetch(other);
        </script></body></html>"#
    );
    let site = Site::new(move |_, target| {
        if target.starts_with("/api/") {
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

    let same: Vec<Seen> = site
        .at(ORIGIN_HOST)
        .into_iter()
        .filter(|seen| seen.target == "/api/same")
        .collect();
    assert_eq!(same.len(), 1, "the same-origin bridge fetch: {same:?}");
    assert!(
        same[0].cookie.contains("sid=asked-secret-11441"),
        "the asked origin gets the cookie through the bridge: {:?}",
        same[0]
    );
    let foreign = site.at(FOREIGN_HOST);
    assert_eq!(
        foreign.len(),
        1,
        "the other-origin bridge fetch: {foreign:?}"
    );
    assert_eq!(
        foreign[0].cookie, "",
        "the foreign request carried a cookie"
    );
    assert!(
        !log.queries().contains(FOREIGN_HOST),
        "the foreign origin was looked up"
    );
}

// ─── redirects off the asked origin ──────────────────────────────────────────

/// The asked page redirects to another origin, and the page it lands on names
/// the asked origin: in a static endpoint, and in a script's own fetch. That
/// page is not the one the user asked for, so the asked origin's cookie does
/// not go along: the request arrives, with no cookie. The first request, to the
/// asked origin, carries it (a positive control).
/// RED on the 1b-2 head so far: the bridge and the endpoint fetch trust the
/// asked URL, not the page that came back.
#[test]
fn a_page_that_landed_on_another_origin_gets_no_cookie_for_the_asked_origin() {
    // Lookups for the asked page alone: a run that goes nowhere, to count by.
    let baseline = {
        let site = Site::new(|_, _| html("<html><body><p>plain</p></body></html>"));
        let (output, log) = run(
            "spa",
            &[ASKED_SID],
            &site,
            &["--wait", "100"],
            &format!("http://{ORIGIN_HOST}/start"),
        );
        assert!(output.status.success(), "{}", stderr(&output));
        log.queries().lines().count()
    };
    assert!(baseline > 0, "the baseline run made no lookup");
    // (page, the host its request goes to): a URL naming the asked origin, and
    // a relative one, which joins to the landing, not to the asked URL.
    let landing_pages = [
        (
            format!(
                r#"<html><body><script>fetch("http://{ORIGIN_HOST}/api/x")</script></body></html>"#
            ),
            ORIGIN_HOST,
        ),
        (
            format!(
                r#"<html><body><script>var u = ["http://", "{ORIGIN_HOST}", "/api/x"].join(""); fetch(u);</script></body></html>"#
            ),
            ORIGIN_HOST,
        ),
        (
            r#"<html><body><script>fetch("/api/x")</script></body></html>"#.to_owned(),
            FOREIGN_HOST,
        ),
        (
            r#"<html><body><script>var u = ["/api", "/x"].join(""); fetch(u);</script></body></html>"#
                .to_owned(),
            FOREIGN_HOST,
        ),
    ];
    for (page, request_host) in landing_pages {
        let site = Site::new(move |host, target| {
            if target.starts_with("/api/x") {
                json(r#"{"ok":true}"#)
            } else if host == FOREIGN_HOST {
                html(&page)
            } else {
                redirect(&format!("http://{FOREIGN_HOST}/landing"))
            }
        });
        let (output, log) = run(
            "spa",
            &[ASKED_SID, FOREIGN_SID],
            &site,
            &["--wait", "100"],
            &format!("http://{ORIGIN_HOST}/start"),
        );
        assert!(output.status.success(), "{}", stderr(&output));
        let asked = site.at(ORIGIN_HOST);
        let start = asked.iter().find(|seen| seen.target == "/start");
        assert!(
            start.is_some_and(|seen| seen.cookie.contains("sid=asked-secret-11441")),
            "the first request carries the cookie: {asked:?}"
        );
        let api: Vec<Seen> = site
            .at(request_host)
            .into_iter()
            .filter(|seen| seen.target == "/api/x")
            .collect();
        assert!(
            !api.is_empty(),
            "the landed page's request arrived at {request_host}"
        );
        for request in api {
            assert_eq!(request.cookie, "", "the landed page got a cookie");
        }
        // Nothing beyond the asked page was looked up (the log reads the same
        // for either origin, so the count is what shows it).
        assert_eq!(
            log.queries().lines().count(),
            baseline,
            "a lookup was made for the landed page: {}",
            log.queries()
        );
    }
}

/// A page of the asked origin that redirects to another origin, or to the same
/// host on another port. The first request carries the cookie (a positive
/// control: the mechanism works), the redirect target receives its request
/// with none, and nothing is looked up for it: the number of sqlite3 calls
/// equals that of a run with no redirect, so a lookup for the other port, which
/// reads like the asked host in the log, would show.
/// Guards if the transport already drops the header there; the result of the
/// raw-client run is recorded, not assumed.
#[test]
fn a_redirect_to_another_origin_or_port_carries_no_cookie() {
    let baseline = {
        let site = Site::new(|_, _| html("<html><body><p>plain</p></body></html>"));
        let (output, log) = run(
            "spa",
            &[ASKED_SID, FOREIGN_SID],
            &site,
            &["--wait", "100"],
            &format!("http://{ORIGIN_HOST}/start"),
        );
        assert!(output.status.success(), "{}", stderr(&output));
        log.queries().lines().count()
    };
    assert!(baseline > 0, "the baseline run made no lookup");
    let other_port = format!("{ORIGIN_HOST}:8081");
    for (location, destination) in [
        (
            format!("http://{FOREIGN_HOST}/landing"),
            FOREIGN_HOST.to_owned(),
        ),
        (format!("http://{other_port}/landing"), other_port.clone()),
    ] {
        let site = Site::new(move |_, target| {
            if target.starts_with("/landing") {
                html("<html><body><p>landed</p></body></html>")
            } else {
                redirect(&location)
            }
        });
        let (output, log) = run(
            "spa",
            &[ASKED_SID, FOREIGN_SID],
            &site,
            &["--wait", "100"],
            &format!("http://{ORIGIN_HOST}/start"),
        );
        assert!(output.status.success(), "{}", stderr(&output));
        let first = site.at(ORIGIN_HOST);
        assert_eq!(
            first.len(),
            1,
            "{destination}: the first request: {first:?}"
        );
        assert!(
            first[0].cookie.contains("sid=asked-secret-11441"),
            "{destination}: the first request carries the cookie: {:?}",
            first[0]
        );
        let landed = site.at(&destination);
        assert_eq!(
            landed.len(),
            1,
            "{destination}: the redirect target was requested: {landed:?}"
        );
        assert_eq!(
            landed[0].cookie, "",
            "{destination}: the redirect target received a cookie"
        );
        assert_eq!(
            log.queries().lines().count(),
            baseline,
            "{destination}: something beyond the asked page was looked up: {}",
            log.queries()
        );
    }
}

// ─── limits: 10 MiB, five redirects ──────────────────────────────────────────

/// The first request is admitted under the default policy; a redirect to a
/// private address is refused and the target is never requested. Both commands.
/// A guard if the transport already refuses it on the 1b-1 head.
#[test]
fn a_redirect_to_a_private_address_is_refused_and_never_requested() {
    for command in ["spa", "context"] {
        let site = Site::new(|_, target| {
            if target.starts_with("/start") {
                redirect("http://10.0.0.5/landing")
            } else {
                html("<html><body><p>landed</p></body></html>")
            }
        });
        let extra: &[&str] = if command == "spa" {
            &["--wait", "0"]
        } else {
            &[]
        };
        let (output, _log) = run(
            command,
            &[ASKED_SID],
            &site,
            extra,
            &format!("http://{ORIGIN_HOST}/start"),
        );
        // The refusal is the policy's, naming the target, not an unrelated
        // failure; the only request was the first one.
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            stderr(&output)
        );
        assert!(
            said.contains("10.0.0.5") && said.contains("denied"),
            "{command}: no policy refusal: {said}"
        );
        let targets: Vec<String> = site.at(ORIGIN_HOST).into_iter().map(|s| s.target).collect();
        assert_eq!(targets, ["/start"], "{command}: the requests");
        assert!(
            site.at("10.0.0.5").is_empty(),
            "{command}: the private target was requested"
        );
    }
}

/// The download cap `nab fetch` applies (`DEFAULT_MAX_BODY_SIZE`).
const CAP: usize = 10 * 1024 * 1024;
/// The start of the note a capped download is given.
const NOTE: &str = "TRUNCATED: the download stopped at the";

/// An HTML page of exactly `len` bytes.
fn page_of(len: usize) -> Vec<u8> {
    let (head, tail) = ("<html><body><p>", "</p></body></html>");
    let mut body = head.as_bytes().to_vec();
    body.resize(len - tail.len(), b'a');
    body.extend_from_slice(tail.as_bytes());
    http_bytes_response("200 OK", Some("text/html; charset=utf-8"), &body)
}

/// `spa` and `context` stop reading a page at 10 MiB and say so; a page of
/// exactly 10 MiB is read whole, with no note. The seeded cookie makes the
/// command take the route that sends a cookie (the raw route on 1b-1).
/// RED on the 1b-1 head (the over-cap half): the raw route reads the whole
/// body and prints no note.
#[test]
fn spa_and_context_cap_a_page_at_10_mib_with_a_note() {
    for command in ["spa", "context"] {
        for (len, expect_note) in [(CAP, false), (CAP + 1, true)] {
            let site = Site::new(move |_, _| page_of(len));
            let extra: &[&str] = if command == "spa" {
                &["--wait", "0"]
            } else {
                &[]
            };
            let (output, _log) = run(
                command,
                &[ASKED_SID],
                &site,
                extra,
                &format!("http://{ORIGIN_HOST}/big"),
            );
            let case = format!("{command}, {len} bytes");
            // The cookie-sending route ran (a positive control), and the run
            // did not fail: a failed fetch would prove nothing about the cap.
            let seen = site.at(ORIGIN_HOST);
            assert_eq!(seen.len(), 1, "{case}: {seen:?}");
            assert!(seen[0].cookie.contains("sid=asked-secret-11441"), "{case}");
            assert!(output.status.success(), "{case}: {}", stderr(&output));
            assert!(
                !String::from_utf8_lossy(&output.stdout).contains("Error fetching"),
                "{case}: the fetch failed"
            );
            // The note is for the terminal, never the output.
            assert!(
                !String::from_utf8_lossy(&output.stdout).contains(NOTE),
                "{case}: the note is in the output"
            );
            assert_eq!(
                stderr(&output).contains(NOTE),
                expect_note,
                "{case}: note on stderr"
            );
            // The note names the bytes the command kept: the cap, not the
            // byte beyond it (MIK-11450 UPB.22). The note's count is the
            // retained body length (src/http_client.rs, truncation note), so a
            // retained extra byte or an early stop prints another number. The
            // prefix and the cap are one substring, so the digits cannot come
            // from a larger number or an unrelated line.
            if expect_note {
                assert!(
                    stderr(&output).contains(&format!("{NOTE} {CAP}-byte cap")),
                    "{case}: the note does not name the retained bytes: {}",
                    stderr(&output)
                );
            }
        }
    }
}

/// Five redirects are followed; the sixth is refused and its target never
/// requested. Both commands.
#[test]
fn spa_and_context_follow_five_redirects_and_refuse_the_sixth() {
    for command in ["spa", "context"] {
        for (hops, expect_landing) in [(5_usize, true), (6, false)] {
            let site = Site::new(move |_, target| {
                let step: usize = target
                    .strip_prefix("/r")
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(hops);
                if target == "/landing" {
                    html("<html><body><p>landed</p></body></html>")
                } else if step + 1 >= hops {
                    redirect("/landing")
                } else {
                    redirect(&format!("/r{}", step + 1))
                }
            });
            let extra: &[&str] = if command == "spa" {
                &["--wait", "0"]
            } else {
                &[]
            };
            let (output, _log) = run(
                command,
                &[ASKED_SID],
                &site,
                extra,
                &format!("http://{ORIGIN_HOST}/r0"),
            );
            // Exactly the requests up to the refused hop, in order.
            let targets: Vec<String> = site
                .at(ORIGIN_HOST)
                .into_iter()
                .map(|seen| seen.target)
                .collect();
            let mut expected: Vec<String> = (0..hops).map(|n| format!("/r{n}")).collect();
            if expect_landing {
                expected.push("/landing".to_owned());
            }
            assert_eq!(targets, expected, "{command}, {hops} redirects");
            if !expect_landing {
                let said = format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    stderr(&output)
                );
                assert!(
                    said.contains("Too many redirects (6 > 5)"),
                    "{command}, {hops} redirects: no refusal: {said}"
                );
            }
        }
    }
}

// ─── submit: the form page, then the form ────────────────────────────────────

/// A form page whose form posts (or gets) to `action`, with a hidden field.
fn form_page(method: &str, action: &str) -> String {
    format!(
        r#"<html><body><form method="{method}" action="{action}">
<input type="hidden" name="token" value="csrf-secret-11437"><input name="email">
</form></body></html>"#
    )
}

/// An HTML reply that also sets the given cookies.
fn html_setting(body: &str, set_cookies: &[&str]) -> Vec<u8> {
    let mut head = String::from("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n");
    for cookie in set_cookies {
        let _ = write!(head, "Set-Cookie: {cookie}\r\n");
    }
    let _ = write!(
        head,
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    head.into_bytes()
}

/// A redirect with the given status line, e.g. `307 Temporary Redirect`.
fn redirect_with(status: &str, location: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status}\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .into_bytes()
}

const SUBMITTED: &str = "<html><body><p>submitted-ok</p></body></html>";

/// The origin's form page at `/form` posting to `/post`, answered `SUBMITTED`.
fn simple_form_site() -> Site {
    let page = form_page("post", "/post");
    Site::new(move |_, target| {
        if target.starts_with("/form") {
            html(&page)
        } else {
            html(SUBMITTED)
        }
    })
}

fn form_url() -> String {
    format!("http://{ORIGIN_HOST}/form")
}

/// `nab submit --cookies chrome` sends the cookie of the page's origin on the
/// form page request and on the submit.
/// RED on main: the submit sends no browser cookie at all.
#[test]
fn submit_cookies_chrome_sends_the_page_origin_cookie() {
    let site = simple_form_site();
    let (output, _log) = run_args(
        "submit",
        &[ASKED_SID],
        &site,
        &["--cookies", "chrome", "--field", "email=a@b.c"],
        &form_url(),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let seen = site.at(ORIGIN_HOST);
    assert_eq!(seen.len(), 2, "the page and the submit: {seen:?}");
    assert_eq!(
        (seen[0].method.as_str(), seen[1].method.as_str()),
        ("GET", "POST")
    );
    for request in &seen {
        assert!(
            request.cookie.contains("sid=asked-secret-11441"),
            "no cookie on {request:?}"
        );
    }
    assert!(seen[1].body.contains("email="), "{:?}", seen[1]);
    assert!(
        seen[1]
            .content_type
            .starts_with("application/x-www-form-urlencoded"),
        "{:?}",
        seen[1]
    );
}

/// With no `--cookies` flag the default (auto) is honoured: the default
/// browser's store is read. Which browser `auto` resolves to depends on the
/// machine, so the proof is either the seeded Chromium cookie on the wire (auto
/// chose chrome) or the notice that the chosen browser's store was not found
/// (it chose another); `--cookies none` shows neither signal, so the test
/// still fails if the default stopped looking for a browser.
/// RED on main: the declared default is dropped and nothing is looked up.
#[test]
fn submit_with_no_cookies_flag_behaves_as_auto() {
    let site = simple_form_site();
    let (output, _log) = run_args("submit", &[ASKED_SID], &site, &[], &form_url());
    assert!(output.status.success(), "{}", stderr(&output));
    let seen = site.at(ORIGIN_HOST);
    assert_eq!(seen.len(), 2, "{seen:?}");
    let sent = seen[0].cookie.contains("sid=asked-secret-11441");
    let looked = stderr(&output).contains("Cookie database not found");
    assert!(
        sent || looked,
        "no cookie lookup: {seen:?}\n{}",
        stderr(&output)
    );
    if sent {
        assert!(
            seen[1].cookie.contains("sid=asked-secret-11441"),
            "{seen:?}"
        );
    }

    // The control: the same run with the browser store switched off.
    let site = simple_form_site();
    let (output, _log) = run_args(
        "submit",
        &[ASKED_SID],
        &site,
        &["--cookies", "none"],
        &form_url(),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(site.at(ORIGIN_HOST)[0].cookie, "");
    assert!(!stderr(&output).contains("Cookie database not found"));
}

/// A form of the asked origin whose action names another site: no browser
/// cookie and no cookie the form page set reaches it, and the foreign origin
/// is never looked up in the browser's store.
#[test]
fn submit_to_a_form_action_on_another_origin_sends_no_cookie() {
    let page = form_page("post", &format!("http://{FOREIGN_HOST}/post"));
    let site = Site::new(move |host, target| {
        if host == FOREIGN_HOST {
            html(SUBMITTED)
        } else if target.starts_with("/form") {
            html_setting(&page, &["csrf=page-token-11437; Path=/"])
        } else {
            html(SUBMITTED)
        }
    });
    let (output, log) = run_args(
        "submit",
        &[ASKED_SID, FOREIGN_SID],
        &site,
        &["--cookies", "chrome"],
        &form_url(),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let foreign = site.at(FOREIGN_HOST);
    assert_eq!(foreign.len(), 1, "{foreign:?}");
    assert_eq!(
        foreign[0].cookie, "",
        "the foreign action received a cookie"
    );
    assert!(
        !log.queries().contains(FOREIGN_HOST),
        "the foreign origin was looked up: {}",
        log.queries()
    );
}

/// A submit redirected to another origin: a 307 replays the POST with its body
/// and no cookie; a 302 becomes a GET with neither.
#[test]
fn submit_post_redirected_to_another_origin_carries_no_cookie() {
    for (status, method, keeps_body) in [
        ("307 Temporary Redirect", "POST", true),
        ("302 Found", "GET", false),
    ] {
        let page = form_page("post", "/post");
        let landing = format!("http://{FOREIGN_HOST}/landing");
        let site = Site::new(move |host, target| {
            if host == FOREIGN_HOST {
                html(SUBMITTED)
            } else if target.starts_with("/form") {
                html(&page)
            } else {
                redirect_with(status, &landing)
            }
        });
        let (output, log) = run_args(
            "submit",
            &[ASKED_SID, FOREIGN_SID],
            &site,
            &["--cookies", "chrome", "--field", "email=a@b.c"],
            &form_url(),
        );
        assert!(output.status.success(), "{status}: {}", stderr(&output));
        let origin = site.at(ORIGIN_HOST);
        assert!(
            origin[1].cookie.contains("sid=asked-secret-11441"),
            "{status}: the submit itself carries the cookie: {origin:?}"
        );
        let foreign = site.at(FOREIGN_HOST);
        assert_eq!(foreign.len(), 1, "{status}: {foreign:?}");
        assert_eq!(foreign[0].method, method, "{status}");
        assert_eq!(
            foreign[0].cookie, "",
            "{status}: the redirect target got a cookie"
        );
        assert_eq!(foreign[0].body.contains("email="), keeps_body, "{status}");
        assert_eq!(
            foreign[0]
                .content_type
                .starts_with("application/x-www-form"),
            keeps_body,
            "{status}: the resent POST keeps its Content-Type"
        );
        assert!(!log.queries().contains(FOREIGN_HOST), "{status}");
    }
}

/// The form page itself moved to another site, which hands back a form that
/// points at the asked origin: nothing is sent to that action, and one line on
/// stderr says why.
#[test]
fn submit_after_the_form_page_left_the_asked_origin_sends_no_cookie() {
    let page = form_page("post", &format!("http://{ORIGIN_HOST}/post"));
    let landing = format!("http://{FOREIGN_HOST}/form-landing");
    let site = Site::new(move |host, target| {
        if host == FOREIGN_HOST {
            html_setting(&page, &["csrf=foreign-token; Path=/"])
        } else if target.starts_with("/form") {
            redirect_with("302 Found", &landing)
        } else {
            html(SUBMITTED)
        }
    });
    let (output, _log) = run_args(
        "submit",
        &[ASKED_SID],
        &site,
        &["--cookies", "chrome"],
        &form_url(),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let origin = site.at(ORIGIN_HOST);
    assert_eq!(origin.len(), 2, "{origin:?}");
    assert!(
        origin[0].cookie.contains("sid="),
        "the asked page: {origin:?}"
    );
    assert_eq!(
        origin[1].cookie, "",
        "the submit carried a cookie: {origin:?}"
    );
    assert!(
        stderr(&output).contains("no cookies are carried into the submit"),
        "no note: {}",
        stderr(&output)
    );
}

/// `--cookies none` reads no browser store, and the cookie the form page set
/// still reaches its own form, as it does today.
#[test]
fn submit_cookies_none_reads_no_browser_but_keeps_the_page_session_cookie() {
    let page = form_page("post", "/post");
    let site = Site::new(move |_, target| {
        if target.starts_with("/form") {
            html_setting(&page, &["csrf=page-token-11437; Path=/"])
        } else {
            html(SUBMITTED)
        }
    });
    let (output, log) = run_args(
        "submit",
        &[ASKED_SID],
        &site,
        &["--cookies", "none"],
        &form_url(),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let seen = site.at(ORIGIN_HOST);
    assert_eq!(seen[0].cookie, "", "the page: {seen:?}");
    assert_eq!(
        seen[1].cookie, "csrf=page-token-11437",
        "the submit: {seen:?}"
    );
    assert!(
        !log.queries().contains(ORIGIN_HOST),
        "the browser was read: {}",
        log.queries()
    );
}

/// The cookies the form page sets travel on their own scope: a path outside the
/// action's does not, a cleared name is not sent, and the page's value of a
/// name replaces the browser's.
#[test]
fn submit_carries_the_form_pages_cookies_by_their_scope() {
    const GONE: Cookie = ("gone", "old-browser-value", ORIGIN_HOST, "/");
    let page = form_page("post", "/post");
    let site = Site::new(move |_, target| {
        if target.starts_with("/form") {
            html_setting(
                &page,
                &[
                    "csrf=page-csrf; Path=/",
                    "scoped=elsewhere; Path=/other",
                    "sid=page-sid; Path=/",
                    "gone=; Max-Age=0; Path=/",
                ],
            )
        } else {
            html(SUBMITTED)
        }
    });
    let (output, _log) = run_args(
        "submit",
        &[ASKED_SID, GONE],
        &site,
        &["--cookies", "chrome"],
        &form_url(),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let cookie = site.at(ORIGIN_HOST)[1].cookie.clone();
    assert!(cookie.contains("csrf=page-csrf"), "{cookie}");
    assert!(cookie.contains("sid=page-sid"), "{cookie}");
    for absent in [
        "scoped=",
        "gone=",
        "asked-secret-11441",
        "old-browser-value",
    ] {
        assert!(!cookie.contains(absent), "{absent} was sent: {cookie}");
    }
}

/// A GET form reaches its action with the encoded fields and the origin's
/// cookie; the hidden value the page chose appears in no output.
#[test]
fn submit_get_form_sends_its_fields_and_the_cookie_and_prints_no_hidden_value() {
    // The action has a fragment: the fields still go into the query.
    let page = form_page("get", "/search#top");
    let site = Site::new(move |_, target| {
        if target.starts_with("/form") {
            html(&page)
        } else {
            html(SUBMITTED)
        }
    });
    let (output, _log) = run_args(
        "submit",
        &[ASKED_SID],
        &site,
        &["--cookies", "chrome", "--field", "email=a@b.c"],
        &form_url(),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let seen = site.at(ORIGIN_HOST);
    assert_eq!(seen[1].method, "GET", "{seen:?}");
    assert!(seen[1].target.starts_with("/search?"), "{seen:?}");
    assert!(
        seen[1].target.contains("token=csrf-secret-11437"),
        "{seen:?}"
    );
    assert!(
        seen[1].cookie.contains("sid=asked-secret-11441"),
        "{seen:?}"
    );
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        stderr(&output)
    );
    assert!(!said.contains("csrf-secret-11437"), "{said}");
}

/// A submit redirected into a private range is refused and never requested.
#[test]
fn submit_redirected_to_a_private_address_is_refused_and_never_requested() {
    let page = form_page("post", "/post");
    let site = Site::new(move |_, target| {
        if target.starts_with("/form") {
            html(&page)
        } else {
            redirect_with("307 Temporary Redirect", "http://10.0.0.5/landing")
        }
    });
    let (output, _log) = run_args(
        "submit",
        &[ASKED_SID],
        &site,
        &["--cookies", "chrome"],
        &form_url(),
    );
    assert!(!output.status.success());
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        stderr(&output)
    );
    assert!(
        said.contains("10.0.0.5") && said.contains("denied"),
        "{said}"
    );
    assert!(
        site.at("10.0.0.5").is_empty(),
        "the private target was requested"
    );
}

/// A GET form's request URL holds its fields. When the submit fails on the
/// redirect limit, the error names the screened action, not that URL.
#[test]
fn submit_get_form_failing_on_the_redirect_limit_prints_no_hidden_value() {
    let page = form_page("get", "/r0");
    let site = Site::new(move |_, target| {
        if target.starts_with("/form") {
            return html(&page);
        }
        let step: u32 = target
            .trim_start_matches("/r")
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse()
            .unwrap_or(0);
        redirect_with("302 Found", &format!("/r{}", step + 1))
    });
    let (output, _log) = run_args(
        "submit",
        &[ASKED_SID],
        &site,
        &["--cookies", "chrome"],
        &form_url(),
    );
    assert!(!output.status.success());
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        stderr(&output)
    );
    assert!(said.contains("Too many redirects"), "{said}");
    assert!(!said.contains("csrf-secret-11437"), "{said}");
}
