// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11441 step 1b-1: the Python route, the merge with the native rows, the
//! exports. End to end through the `nab` binary and the local bench proxy;
//! hosts are IP literals. A fake `python3` and a fake `sqlite3` are built in a
//! temporary directory per test and put first on PATH of the CHILD process
//! only, never of the test process (parallel tests share its environment).

#![cfg(unix)]

mod common;

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::bench::{Bench, ORIGIN_HOST, PROXY_ENV_VARS, http_bytes_response};
use common::nab_in;
use tempfile::TempDir;

const SECRET: &str = "S3CRET-11441";

/// One seeded Chromium row; the strings go into SQL as they are.
#[derive(Clone)]
struct Row {
    name: &'static str,
    value: &'static str,
    encrypted_hex: &'static str,
    host_key: &'static str,
    path: &'static str,
    expires_utc: &'static str,
    is_secure: &'static str,
    is_httponly: &'static str,
    top_frame_site_key: &'static str,
}

impl Row {
    /// A plaintext host-only session cookie of the bench's origin.
    fn plain(name: &'static str) -> Self {
        Self {
            name,
            value: SECRET,
            encrypted_hex: "",
            host_key: ORIGIN_HOST,
            path: "/",
            expires_utc: "0",
            is_secure: "0",
            is_httponly: "0",
            top_frame_site_key: "",
        }
    }
}

fn chrome_cookie_db(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    let root = home.join("Library/Application Support/Google/Chrome");
    #[cfg(not(target_os = "macos"))]
    let root = home.join(".config/google-chrome");
    root.join("Default/Cookies")
}

/// Where the platform keeps the Firefox candidate path under `home`.
fn firefox_candidate(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    let path = home.join("Library/Application Support/Firefox/Profiles");
    #[cfg(not(target_os = "macos"))]
    let path = home.join(".mozilla/firefox");
    path
}

/// Seed a Chromium `Cookies` database with the `sqlite3` CLI.
fn seed_chrome(home: &Path, rows: &[Row]) {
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
    for (n, row) in rows.iter().enumerate() {
        write!(
            sql,
            "INSERT INTO cookies (creation_utc, host_key, top_frame_site_key, name, \
             value, encrypted_value, path, expires_utc, is_secure, is_httponly) \
             VALUES ({}, '{}', '{}', '{}', '{}', x'{}', '{}', {}, {}, {});",
            n + 1,
            row.host_key,
            row.top_frame_site_key,
            row.name,
            row.value,
            row.encrypted_hex,
            row.path,
            row.expires_utc,
            row.is_secure,
            row.is_httponly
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

/// Fake `python3` and `sqlite3` executables for the child's PATH.
struct Shims {
    dir: TempDir,
    /// Extra environment for the child process only.
    env: Vec<(&'static str, OsString)>,
}

impl Shims {
    fn new() -> Self {
        Self {
            dir: TempDir::new().unwrap(),
            env: Vec::new(),
        }
    }

    fn with_env(mut self, key: &'static str, value: OsString) -> Self {
        self.env.push((key, value));
        self
    }

    fn script(&self, name: &str, body: &str) {
        let path = self.dir.path().join(name);
        common::write_executable(&path, &format!("#!/bin/sh\n{body}\n"));
    }

    /// `python3` records each start and prints `json` (whatever its arguments).
    fn python_prints(&self, json: &str) {
        std::fs::write(self.dir.path().join("python.json"), json).unwrap();
        let dir = self.dir.path().display();
        // Each start also records its argument count and last argument ("4 <path>"
        // when a database path was passed after `-c <script> <host list>`).
        self.script(
            "python3",
            &format!(
                "echo started >> '{dir}/python.started'\n\
                 n=$#\nfor a; do last=\"$a\"; done\n\
                 printf 'ARGS %s %s\\n' \"$n\" \"$last\" >> '{dir}/python.args'\n\
                 cat '{dir}/python.json'"
            ),
        );
    }

    /// The `ARGS <count> <last argument>` lines the fake `python3` recorded.
    #[cfg(not(target_os = "macos"))]
    fn python_arg_lines(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("python.args"))
            .unwrap_or_default()
            .lines()
            .filter(|line| line.starts_with("ARGS "))
            .map(str::to_owned)
            .collect()
    }

    /// `sqlite3` records each call and fails, as on a file that is no database.
    fn sqlite_records(&self) {
        let dir = self.dir.path().display();
        self.script(
            "sqlite3",
            &format!("echo called >> '{dir}/sqlite.called'\nexit 1"),
        );
    }

    fn python_started(&self) -> bool {
        self.dir.path().join("python.started").exists()
    }

    fn sqlite_called(&self) -> bool {
        self.dir.path().join("sqlite.called").exists()
    }

    /// The shim directory first, then the caller's PATH: for the child only.
    fn path(&self) -> OsString {
        let mut path = OsString::from(self.dir.path());
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        path
    }
}

/// What one `nab fetch` run through the bench saw.
struct Run {
    /// The `Cookie` header values the destination received, lower-cased.
    cookie_headers: Vec<String>,
    stderr: String,
}

impl Run {
    fn cookie(&self) -> String {
        self.cookie_headers.join(" | ")
    }
}

/// `nab fetch --cookies <browser>` of `http://ORIGIN_HOST<path>` through the
/// bench, with `shims` first on the child's PATH.
fn fetch(profile: &TempDir, shims: &Shims, browser: &str, path: &str) -> Run {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let record = Arc::clone(&seen);
    let bench = Bench::with_handler(Arc::new(move |request: &str| {
        let cookie = request
            .lines()
            .find(|line| line.to_ascii_lowercase().starts_with("cookie:"))
            .map(str::to_ascii_lowercase);
        record.lock().unwrap().push(cookie.unwrap_or_default());
        http_bytes_response(
            "200 OK",
            Some("text/html; charset=utf-8"),
            b"<html><body><h1>ok</h1></body></html>",
        )
    }));
    let mut command = nab_in(profile);
    for var in PROXY_ENV_VARS {
        command.env_remove(var);
    }
    for (key, value) in &shims.env {
        command.env(key, value);
    }
    let output = command
        .env("PATH", shims.path())
        .args(["fetch", "--cookies", browser, "--proxy", &bench.url()])
        .arg(format!("http://{ORIGIN_HOST}{path}"))
        .timeout(Duration::from_secs(150))
        .output()
        .expect("run nab");
    assert!(output.status.success(), "nab failed: {output:?}");
    bench
        .wait_for_requests(1, Duration::from_secs(90))
        .expect("the destination received the request");
    let cookie_headers = seen.lock().unwrap().clone();
    assert_eq!(cookie_headers.len(), 1, "{cookie_headers:?}");
    Run {
        cookie_headers,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// One cookie record as the Python route prints it (a host-only cookie of the
/// bench's origin). `expires` is Unix seconds, `None` for a session cookie.
fn record(name: &str, value: &str, path: &str, secure: bool, expires: Option<u64>) -> String {
    let expires = expires.map_or_else(|| "null".to_owned(), |secs| secs.to_string());
    format!(
        r#"{{"name":"{name}","value":"{value}","domain":"{ORIGIN_HOST}","path":"{path}","secure":{secure},"http_only":false,"expires":{expires},"domain_specified":false,"domain_initial_dot":false,"path_specified":true}}"#
    )
}

// ─── A2: the Python route end to end ─────────────────────────────────────────

/// Through the Python route (Firefox, with a fake `python3`) a cookie is sent
/// only where its scope allows: over http, to its own path, while unexpired.
/// RED on the 1a head: the Python parser reads a name-to-value map, parses
/// this list as nothing, so the cookies that MUST be sent are not sent.
#[test]
fn the_python_route_sends_only_what_the_scope_allows() {
    let profile = TempDir::new().unwrap();
    let shims = Shims::new();
    let records = [
        record("plain", "vp1-9f3a", "/", false, None),
        record("secure", "vs1-9f3a", "/", true, None),
        record("deep", "vd1-9f3a", "/a", false, None),
        record("gone", "vg1-9f3a", "/", false, Some(1)),
        record("dup", "vroot-9f3a", "/", false, None),
        record("dup", "vdeeper-9f3a", "/a", false, None),
    ];
    shims.python_prints(&format!("[{}]", records.join(",")));
    check_scope_cases(&profile, &shims);
}

/// The cases both Python-route tests assert: `plain` and the root `dup` reach
/// `/`; `secure`, `deep`, `gone` and the deeper `dup` do not; under `/a/x` the
/// path cookie and both dups are sent (longest path first); `secure` and `gone`
/// still are not. The cookie values are sentinels (`vp1-9f3a`, `vs1-9f3a`,
/// `vd1-9f3a`, `vg1-9f3a`, `vroot-9f3a`, `vdeeper-9f3a`): none may appear in
/// the diagnostics of either request, in any formatting.
fn check_scope_cases(profile: &TempDir, shims: &Shims) {
    let root = fetch(profile, shims, "firefox", "/");
    let top = root.cookie();
    assert!(
        top.contains("plain=vp1-9f3a"),
        "a plain cookie is sent: {top}"
    );
    assert!(
        top.contains("dup=vroot-9f3a"),
        "the root cookie is sent: {top}"
    );
    for hidden in ["secure=", "deep=", "gone=", "dup=vdeeper-9f3a"] {
        assert!(!top.contains(hidden), "{hidden} must not reach /: {top}");
    }

    let under_run = fetch(profile, shims, "firefox", "/a/x");
    let under = under_run.cookie();
    assert!(
        under.contains("deep=vd1-9f3a"),
        "a path cookie under its path: {under}"
    );
    let first = under
        .find("dup=vdeeper-9f3a")
        .expect("the deeper dup is sent");
    let second = under
        .find("dup=vroot-9f3a")
        .expect("the root dup is sent too");
    assert!(first < second, "longest path first: {under}");
    for hidden in ["secure=", "gone="] {
        assert!(
            !under.contains(hidden),
            "{hidden} must not reach /a/x: {under}"
        );
    }
    // No cookie value reaches the diagnostics of either request.
    for stderr in [&root.stderr, &under_run.stderr] {
        for value in [
            "vp1-9f3a",
            "vs1-9f3a",
            "vd1-9f3a",
            "vg1-9f3a",
            "vroot-9f3a",
            "vdeeper-9f3a",
        ] {
            assert!(!stderr.contains(value), "a cookie value reached stderr");
        }
    }
}

// ─── B2: Firefox goes straight to Python ─────────────────────────────────────

/// With a Firefox candidate present, Firefox is read by Python alone: the
/// native attempt (a copy and an sqlite3 query of a file that is no cookie
/// database) is gone. RED on the 1a head, which runs the native attempt first:
/// the fake `sqlite3` is called there.
#[test]
fn firefox_goes_straight_to_python() {
    let profile = TempDir::new().unwrap();
    let candidate = firefox_candidate(profile.path());
    std::fs::create_dir_all(candidate.parent().unwrap()).unwrap();
    std::fs::write(&candidate, b"not a cookie database").unwrap();
    let shims = Shims::new();
    shims.python_prints("[]");
    shims.sqlite_records();

    let _ = fetch(&profile, &shims, "firefox", "/");

    assert!(shims.python_started(), "the Python route did not run");
    assert!(!shims.sqlite_called(), "the native attempt ran first");
}

/// The keychain gate stays: with prompts forbidden the Python read does not run.
/// GUARD: passes on the 1a head and must keep passing.
#[test]
fn keychain_never_does_not_start_python() {
    let profile = TempDir::new().unwrap();
    let shims = Shims::new();
    shims.python_prints("[]");
    let seen: Arc<Mutex<u32>> = Arc::default();
    let counter = Arc::clone(&seen);
    let bench = Bench::with_handler(Arc::new(move |_request: &str| {
        *counter.lock().unwrap() += 1;
        http_bytes_response("200 OK", Some("text/html"), b"<html></html>")
    }));
    let mut command = nab_in(&profile);
    for var in PROXY_ENV_VARS {
        command.env_remove(var);
    }
    let output = command
        .env("PATH", shims.path())
        .env("NAB_KEYCHAIN_INTERACTION", "never")
        .args(["fetch", "--cookies", "firefox", "--proxy", &bench.url()])
        .arg(format!("http://{ORIGIN_HOST}/"))
        .timeout(Duration::from_secs(150))
        .output()
        .expect("run nab");
    assert!(output.status.success(), "nab failed: {output:?}");
    assert!(!shims.python_started(), "python3 started under `never`");
}

// ─── A5, A6, A7: the exports ─────────────────────────────────────────────────

/// `nab cookies export <ORIGIN_HOST> --cookies chrome --format <format>` over a
/// seeded profile; returns the exported text. The real `sqlite3` is used.
fn export(profile: &TempDir, format: &str) -> String {
    let out = profile.path().join(format!("export.{format}"));
    let output = nab_in(profile)
        .args(["cookies", "export", ORIGIN_HOST, "--cookies", "chrome"])
        .args(["--format", format])
        .arg("--output")
        .arg(&out)
        .timeout(Duration::from_secs(150))
        .output()
        .expect("run nab");
    assert!(output.status.success(), "nab failed: {output:?}");
    std::fs::read_to_string(&out).unwrap_or_default()
}

/// A partitioned row never reaches an export, in either format, whether the
/// store also holds an ordinary cookie (mixed) or nothing else (partition-only,
/// where the export's flat fallback must not bring the row back). RED on the 1a
/// head: the rich read exports the row, and the fallback restores it.
#[test]
fn a_partitioned_row_is_absent_from_both_exports() {
    let hidden = Row {
        value: "hidden-value-5",
        top_frame_site_key: "https://top.example",
        ..Row::plain("hide")
    };
    let kept = Row {
        value: "kept-value-5",
        ..Row::plain("keep")
    };
    for format in ["netscape", "playwright"] {
        let mixed = TempDir::new().unwrap();
        seed_chrome(mixed.path(), &[kept.clone(), hidden.clone()]);
        let text = export(&mixed, format);
        assert!(
            text.contains("kept-value-5"),
            "{format}: the ordinary cookie is exported"
        );
        assert!(
            !text.contains("hidden-value-5"),
            "{format}: a partitioned row is exported"
        );

        let only = TempDir::new().unwrap();
        seed_chrome(only.path(), std::slice::from_ref(&hidden));
        let text = export(&only, format);
        assert!(
            !text.contains("hidden-value-5"),
            "{format}: the flat fallback restored a partitioned row"
        );
    }
}

/// The Netscape file carries each cookie's real attributes: domain and
/// include-subdomains flag, path, Secure, expiry, `HttpOnly` prefix. RED on the
/// 1a head: every row is written with path `/`, Secure FALSE and expiry 0, and
/// the domain flags come from the query, not the row.
#[test]
fn netscape_export_carries_the_rows_real_attributes() {
    let host = ORIGIN_HOST;
    let rows = [
        Row::plain("plain"),
        Row {
            path: "/a",
            ..Row::plain("deep")
        },
        Row {
            is_secure: "1",
            ..Row::plain("sec")
        },
        // Chromium microseconds since 1601; 1855526400 is its Unix seconds.
        Row {
            expires_utc: "13500000000000000",
            ..Row::plain("dated")
        },
        Row {
            is_httponly: "1",
            ..Row::plain("http")
        },
        Row {
            value: "root",
            ..Row::plain("dup")
        },
        Row {
            value: "deeper",
            path: "/a",
            ..Row::plain("dup")
        },
        Row {
            host_key: ".93.184.216.34",
            ..Row::plain("dom")
        },
    ];
    let profile = TempDir::new().unwrap();
    seed_chrome(profile.path(), &rows);
    let text = export(&profile, "netscape");
    let lines: Vec<&str> = text.lines().collect();
    let v = SECRET;
    let expected = [
        format!("{host}\tFALSE\t/\tFALSE\t0\tplain\t{v}"),
        format!("{host}\tFALSE\t/a\tFALSE\t0\tdeep\t{v}"),
        format!("{host}\tFALSE\t/\tTRUE\t0\tsec\t{v}"),
        format!("{host}\tFALSE\t/\tFALSE\t1855526400\tdated\t{v}"),
        format!("#HttpOnly_{host}\tFALSE\t/\tFALSE\t0\thttp\t{v}"),
        format!("{host}\tFALSE\t/\tFALSE\t0\tdup\troot"),
        format!("{host}\tFALSE\t/a\tFALSE\t0\tdup\tdeeper"),
        format!(".{host}\tTRUE\t/\tFALSE\t0\tdom\t{v}"),
    ];
    for line in &expected {
        assert!(
            lines.contains(&line.as_str()),
            "missing line {line:?} in:\n{text}"
        );
    }
}

// ─── A1: the real script, fed real cookiejar objects ─────────────────────────

/// A stub `browser_cookie3` package whose `firefox()` returns a real
/// `http.cookiejar.CookieJar` of real `Cookie` objects (host-only cookies of
/// the bench's origin), so the library's own script text runs unchanged.
const STUB_BROWSER_COOKIE3: &str = r#"
import http.cookiejar as cj

def _cookie(name, value, path, secure=False, expires=None, rest=None):
    return cj.Cookie(0, name, value, None, False, "93.184.216.34", False, False,
                     path, True, secure, expires, expires is None, None, None, rest or {})

def firefox():
    jar = cj.CookieJar()
    for c in [
        _cookie("plain", "vp1-9f3a", "/"),
        _cookie("secure", "vs1-9f3a", "/", secure=True),
        _cookie("deep", "vd1-9f3a", "/a"),
        _cookie("gone", "vg1-9f3a", "/", expires=1),
        _cookie("dup", "vroot-9f3a", "/"),
        _cookie("dup", "vdeeper-9f3a", "/a"),
        # browser_cookie3 spells the attribute "HTTPOnly".
        _cookie("httponly", "vh1-9f3a", "/", rest={"HTTPOnly": ""}),
    ]:
        jar.set_cookie(c)
    return jar

chrome = brave = safari = firefox
"#;

/// The library's own Python script, run for real over a stub module, delivers
/// the same scoped cookies as the fake-`python3` test: the script serialises the
/// cookiejar attributes (secure, path, expires, domain) and the route honours
/// them. Needs `python3` on the machine (the module `browser_cookie3` is stubbed).
/// RED on the 1a head: the script prints a name-to-value map, so `secure`,
/// `deep`-under-`/`, `gone` and the deeper `dup` all reach `/`.
#[test]
fn the_real_script_serialises_cookiejar_attributes() {
    // A machine without python3 fails here, loudly, rather than skipping.
    assert!(
        StdCommand::new("python3").arg("--version").output().is_ok(),
        "python3 is not installed; this test needs it"
    );
    let stub_dir = TempDir::new().unwrap();
    std::fs::write(
        stub_dir.path().join("browser_cookie3.py"),
        STUB_BROWSER_COOKIE3,
    )
    .unwrap();
    let shims = Shims::new().with_env("PYTHONPATH", stub_dir.path().into());
    let profile = TempDir::new().unwrap();
    check_scope_cases(&profile, &shims);

    // The module marks HttpOnly as "HTTPOnly": the Netscape export keeps it.
    let out = profile.path().join("export.txt");
    let mut command = nab_in(&profile);
    for (key, value) in &shims.env {
        command.env(key, value);
    }
    let output = command
        .args(["cookies", "export", ORIGIN_HOST, "--cookies", "firefox"])
        .args(["--format", "netscape"])
        .arg("--output")
        .arg(&out)
        .timeout(Duration::from_secs(150))
        .output()
        .expect("run nab");
    assert!(output.status.success(), "nab failed: {output:?}");
    let text = std::fs::read_to_string(&out).unwrap_or_default();
    assert!(
        text.lines()
            .any(|line| line.starts_with("#HttpOnly_") && line.contains("\thttponly\t")),
        "the HttpOnly cookie keeps its prefix: {text}"
    );
}

// ─── A8: the merge with the native rows (platforms without a key) ────────────

/// The fake `python3` was started, and every start got exactly the native
/// database's path as its last argument, after `-c <script> <host list>`: Python
/// reads the store the native rows came from, and no other.
#[cfg(not(target_os = "macos"))]
fn assert_python_read_the_native_database(profile: &TempDir, shims: &Shims) {
    let expected = format!("ARGS 4 {}", chrome_cookie_db(profile.path()).display());
    let lines = shims.python_arg_lines();
    assert!(!lines.is_empty(), "python3 was never started");
    for line in &lines {
        assert_eq!(*line, expected);
    }
}

/// On a platform where nab has no key for encrypted Chromium rows, Python
/// supplies the values and the native rows the scope. A uniquely matched cookie
/// is recovered and sent (with the native scope); a cookie matching two native
/// rows (a host-only and a domain-wide one) and a cookie with no native row are
/// dropped, counted by reason on stderr, and no value appears there. The format
/// of the two count lines is the contract of this test.
/// RED on the 1a head: the Python parser reads the list as nothing, so the
/// uniquely matched cookie is not recovered and no counts exist.
#[cfg(not(target_os = "macos"))]
#[test]
fn the_merge_recovers_unique_matches_and_counts_the_drops() {
    let sealed = |name, host_key| Row {
        value: "",
        encrypted_hex: "763130aabbccddeeff",
        host_key,
        ..Row::plain(name)
    };
    let profile = TempDir::new().unwrap();
    seed_chrome(
        profile.path(),
        &[
            sealed("ctl", ORIGIN_HOST),
            sealed("amb", ORIGIN_HOST),
            sealed("amb", ".93.184.216.34"),
        ],
    );
    let shims = Shims::new();
    shims.python_prints(&format!(
        "[{}]",
        [
            record("ctl", "ctlval", "/", false, None),
            record("amb", "ambval", "/", false, None),
            record("ghost", "ghostval", "/", false, None),
        ]
        .join(",")
    ));

    let run = fetch(&profile, &shims, "chrome", "/");
    assert_python_read_the_native_database(&profile, &shims);

    let sent = run.cookie();
    assert!(
        sent.contains("ctl=ctlval"),
        "the unique match is recovered: {sent}"
    );
    assert!(
        !sent.contains("amb="),
        "an ambiguous cookie is dropped: {sent}"
    );
    assert!(
        !sent.contains("ghost="),
        "a cookie with no native row is dropped: {sent}"
    );
    assert!(
        run.stderr.contains("dropped (ambiguous): 1"),
        "{}",
        run.stderr
    );
    assert!(
        run.stderr.contains("dropped (no native record): 1"),
        "{}",
        run.stderr
    );
    for value in ["ctlval", "ambval", "ghostval"] {
        assert!(!run.stderr.contains(value), "a value reached stderr");
    }
}

/// `nab cookies export` over a seeded Chromium profile with `shims` first on the
/// child's PATH; returns the exported text.
#[cfg(not(target_os = "macos"))]
fn export_with(profile: &TempDir, shims: &Shims, format: &str) -> String {
    let out = profile.path().join(format!("export.{format}"));
    let output = nab_in(profile)
        .env("PATH", shims.path())
        .args(["cookies", "export", ORIGIN_HOST, "--cookies", "chrome"])
        .args(["--format", format])
        .arg("--output")
        .arg(&out)
        .timeout(Duration::from_secs(150))
        .output()
        .expect("run nab");
    assert!(output.status.success(), "nab failed: {output:?}");
    std::fs::read_to_string(&out).unwrap_or_default()
}

/// A store with a readable partitioned row beside an ordinary row no key opens:
/// the export recovers the ordinary value through the merge and never brings
/// the partitioned one back, even though Python reports both. Both formats.
#[cfg(not(target_os = "macos"))]
#[test]
fn a_partitioned_row_beside_a_sealed_row_is_not_exported() {
    let profile = TempDir::new().unwrap();
    seed_chrome(
        profile.path(),
        &[
            Row {
                value: "hidden-value-9",
                top_frame_site_key: "https://top.example",
                ..Row::plain("hide")
            },
            Row {
                value: "",
                encrypted_hex: "763130aabbccddeeff",
                ..Row::plain("ord")
            },
        ],
    );
    let shims = Shims::new();
    shims.python_prints(&format!(
        "[{}]",
        [
            record("hide", "hidden-value-9", "/", false, None),
            record("ord", "ordval-9", "/", false, None),
        ]
        .join(",")
    ));
    for format in ["netscape", "playwright"] {
        let text = export_with(&profile, &shims, format);
        assert_python_read_the_native_database(&profile, &shims);
        assert!(
            !text.contains("hidden-value-9"),
            "{format}: a partitioned row was exported"
        );
        assert!(
            text.contains("ordval-9"),
            "{format}: the ordinary value is recovered: {text}"
        );
    }
}
