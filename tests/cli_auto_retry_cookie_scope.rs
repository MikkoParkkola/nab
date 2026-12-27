// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The automatic browser-profile retry judges each profile's cookies hop by
//! hop, and does not run when the caller typed a Cookie header (MIK-11441
//! SCOPE.8 and SCOPE.14).
//!
//! Two throwaway Chromium profiles (Chrome and Brave) sit under a private
//! home, each holding one plaintext cookie scoped to `/private`. `nab fetch`
//! with the default `--cookies auto` goes through a local bench proxy that
//! plays a site: a request with no profile cookie, and the first one with
//! one, gets a Cloudflare challenge; the next profile-bearing request is
//! redirected to `/public/next`, which answers with a marker. Which profile
//! `auto` tries first does not matter: that one is challenged and the retry
//! takes the other.

mod common;

const CHROME_VALUE: &str = "CHROMEVAL11441";
const BRAVE_VALUE: &str = "BRAVEVAL11441";
const MARKER: &str = "AFTER-REDIRECT-MARKER-11441";

/// Where a Chromium-family browser keeps its cookie file under `home`: the
/// folder it uses on macOS and the one it uses elsewhere (Chrome and Brave
/// name theirs differently on Linux).
fn profile_db(home: &std::path::Path, mac_dir: &str, linux_dir: &str) -> std::path::PathBuf {
    let folder = if cfg!(target_os = "macos") {
        format!("Library/Application Support/{mac_dir}")
    } else {
        format!(".config/{linux_dir}")
    };
    home.join(folder).join("Default/Cookies")
}

/// The SQL of a minimal Chromium cookie file with one plaintext `sid` cookie
/// for `host`, scoped to `/private`. One table lists each column with its
/// type and the seeded value (`None`: the column's default).
fn cookie_file_sql(host: &str, value: &str) -> String {
    let host = format!("'{host}'");
    let value = format!("'{value}'");
    let columns: [(&str, &str, Option<&str>); 11] = [
        ("creation_utc", "INTEGER", Some("1")),
        ("host_key", "TEXT", Some(&host)),
        ("top_frame_site_key", "TEXT DEFAULT ''", None),
        ("name", "TEXT", Some("'sid'")),
        ("value", "TEXT", Some(&value)),
        ("encrypted_value", "BLOB DEFAULT x''", None),
        ("path", "TEXT", Some("'/private'")),
        ("expires_utc", "INTEGER", Some("0")),
        ("is_secure", "INTEGER", Some("0")),
        ("is_httponly", "INTEGER", Some("0")),
        ("samesite", "INTEGER DEFAULT -1", None),
    ];
    let declared: Vec<String> = columns
        .iter()
        .map(|(name, kind, _)| format!("{name} {kind}"))
        .collect();
    let seeded: Vec<(&str, &str)> = columns
        .iter()
        .filter_map(|(name, _, seed)| seed.map(|seed| (*name, seed)))
        .collect();
    let names: Vec<&str> = seeded.iter().map(|(name, _)| *name).collect();
    let values: Vec<&str> = seeded.iter().map(|(_, seed)| *seed).collect();
    [
        "CREATE TABLE meta (key TEXT, value TEXT)".to_owned(),
        "INSERT INTO meta VALUES ('version', '24')".to_owned(),
        format!("CREATE TABLE cookies ({})", declared.join(", ")),
        format!(
            "INSERT INTO cookies ({}) VALUES ({})",
            names.join(", "),
            values.join(", ")
        ),
    ]
    .join(";\n")
}

/// Writes one profile's cookie file with the `sqlite3` CLI.
fn seed(db: &std::path::Path, value: &str) {
    let folder = db.parent().expect("a cookie file has a folder");
    std::fs::create_dir_all(folder).expect("create the profile folder");
    let sql = cookie_file_sql(common::bench::ORIGIN_HOST, value);
    let result = std::process::Command::new("sqlite3")
        .args([db.as_os_str(), std::ffi::OsStr::new(&sql)])
        .output()
        .expect("start sqlite3");
    assert!(
        result.status.success(),
        "{}: {}",
        db.display(),
        String::from_utf8_lossy(&result.stderr)
    );
}

/// A private home holding a Chrome profile and a Brave profile.
fn home_with_two_profiles() -> tempfile::TempDir {
    let home = tempfile::TempDir::new().unwrap();
    seed(
        &profile_db(home.path(), "Google/Chrome", "google-chrome"),
        CHROME_VALUE,
    );
    seed(
        &profile_db(
            home.path(),
            "BraveSoftware/Brave-Browser",
            "BraveSoftware/Brave-Browser",
        ),
        BRAVE_VALUE,
    );
    home
}

/// A Cloudflare interstitial: the kind of answer the retry treats as a
/// challenge.
fn challenge() -> Vec<u8> {
    let script = "https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1?ray=1";
    let padding = "x".repeat(8_000);
    let body = format!(
        "<html><head><title>Just a moment...</title></head><body>\
         <script src=\"{script}\"></script><script>/* {padding} */</script>\
         </body></html>"
    );
    reply(
        "403 Forbidden",
        &[("Content-Type", "text/html; charset=utf-8")],
        &body,
    )
}

/// An HTTP reply with the given status line text, headers and body.
fn reply(status: &str, headers: &[(&str, &str)], body: &str) -> Vec<u8> {
    use std::fmt::Write as _;
    let mut text = format!("HTTP/1.1 {status}\r\n");
    for (name, value) in headers {
        let _ = write!(text, "{name}: {value}\r\n");
    }
    let _ = write!(
        text,
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    text.into_bytes()
}

/// One request the site saw: its method, path, the value of every `Cookie`
/// field, its other headers (lower-cased `name: value`) and its body.
#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    cookies: Vec<String>,
    headers: Vec<String>,
    body: String,
}

fn parse(request: &str) -> Seen {
    let line = request.lines().next().unwrap_or_default();
    let method = line
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_owned();
    let target = line.split_whitespace().nth(1).unwrap_or_default();
    let origin = format!("http://{}", common::bench::ORIGIN_HOST);
    let path = target.strip_prefix(&origin).unwrap_or(target).to_owned();
    let (head, body) = request.split_once("\r\n\r\n").unwrap_or((request, ""));
    let cookies = head
        .lines()
        .filter_map(|header| {
            let (name, value) = header.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("cookie")
                .then(|| value.trim().to_owned())
        })
        .collect();
    let headers = head.lines().skip(1).map(str::to_ascii_lowercase).collect();
    Seen {
        method,
        path,
        cookies,
        headers,
        body: body.to_owned(),
    }
}

/// What a run of the program left behind: what the site saw, in order, and the
/// program's exit status and output.
struct Outcome {
    seen: Vec<Seen>,
    success: bool,
    stdout: String,
    stderr: String,
}

impl Outcome {
    /// The outcome as one string for an assertion message.
    fn describe(&self) -> String {
        format!(
            "success={} seen={:?}\nstdout: {}\nstderr: {}",
            self.success, self.seen, self.stdout, self.stderr
        )
    }
}

/// Runs `nab fetch` on the site's `/private/start` with the extra arguments,
/// the site answering as `site` says.
fn run(
    home: &tempfile::TempDir,
    extra: &[&str],
    site: impl Fn(&Seen) -> Vec<u8> + Send + Sync + 'static,
) -> Outcome {
    use std::sync::{Arc, Mutex};
    let log: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let record = Arc::clone(&log);
    let handler: common::bench::Handler = Arc::new(move |request: &str| {
        let seen = parse(request);
        record.lock().unwrap().push(seen.clone());
        site(&seen)
    });
    let bench = common::bench::Bench::with_handler(handler);
    let mut command = common::nab_in(home);
    for var in common::bench::PROXY_ENV_VARS {
        command.env_remove(var);
    }
    let start = format!("http://{}/private/start", common::bench::ORIGIN_HOST);
    let output = command
        .env("NAB_KEYCHAIN_INTERACTION", "never")
        .args(["fetch", "--proxy", &bench.url()])
        .args(extra)
        .arg(start)
        .timeout(std::time::Duration::from_secs(150))
        .output()
        .expect("run nab fetch");
    let seen = log.lock().unwrap().clone();
    Outcome {
        seen,
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// SCOPE.8: the retry's request goes through the per-hop chain. The first
/// profile tried is challenged; the retry takes the other one, and its exact
/// cookie goes to `/private/start`, while the redirect target `/public/next`,
/// outside the cookie's path, gets none. The site redirects a profile-bearing
/// request only when its cookie differs from the one already challenged, so a
/// retry that repeated the first profile would fail here. This pins the
/// retry's behaviour on the wire; it passes before and after this change.
#[test]
fn the_automatic_retry_sends_its_profiles_cookie_only_where_its_path_allows() {
    use std::sync::{Arc, Mutex};
    let home = home_with_two_profiles();
    let challenged: Arc<Mutex<Option<Vec<String>>>> = Arc::default();
    let outcome = run(&home, &[], move |request| {
        if request.path == "/public/next" {
            let page =
                format!("<html><body><h1>{MARKER}</h1><p>Reached by the retry.</p></body></html>");
            return reply(
                "200 OK",
                &[("Content-Type", "text/html; charset=utf-8")],
                &page,
            );
        }
        let carries = request.cookies.iter().any(|c| c.contains("sid="));
        if !carries {
            return challenge();
        }
        let mut first = challenged.lock().unwrap();
        match first.as_ref() {
            None => {
                *first = Some(request.cookies.clone());
                challenge()
            }
            Some(earlier) if *earlier == request.cookies => challenge(),
            Some(_) => {
                let target = format!("http://{}/public/next", common::bench::ORIGIN_HOST);
                reply("302 Found", &[("Location", &target)], "")
            }
        }
    });
    let report = outcome.describe();

    let bearing: Vec<&Seen> = outcome
        .seen
        .iter()
        .filter(|r| r.path == "/private/start" && !r.cookies.is_empty())
        .collect();
    assert_eq!(
        bearing.len(),
        2,
        "the first profile is challenged and the retry takes the other: {report}"
    );
    let exact = [
        vec![format!("sid={CHROME_VALUE}")],
        vec![format!("sid={BRAVE_VALUE}")],
    ];
    for request in &bearing {
        assert!(
            exact.contains(&request.cookies),
            "a request carries exactly one profile's cookie: {report}"
        );
    }
    assert_ne!(
        bearing[0].cookies, bearing[1].cookies,
        "the two attempts carry different profiles' cookies: {report}"
    );
    let hop = outcome
        .seen
        .iter()
        .find(|r| r.path == "/public/next")
        .unwrap_or_else(|| panic!("the redirect was not followed: {report}"));
    assert!(
        hop.cookies.is_empty(),
        "/public/next is outside the cookie's path: {report}"
    );
    assert!(outcome.success, "the fetch failed: {report}");
    assert!(
        outcome.stdout.contains(MARKER),
        "the page printed is the one the retry reached: {report}"
    );
}

/// SCOPE.14: a Cookie header the caller typed replaces the browser import, so
/// no other profile can change the answer. The site challenges every request,
/// so a retry shows as extra requests: one per available profile on the base.
#[test]
fn a_typed_cookie_header_is_not_repeated_for_other_profiles() {
    let home = home_with_two_profiles();
    let outcome = run(&home, &["--add-header", "Cookie: typed=1"], |_| challenge());
    let report = outcome.describe();
    assert_eq!(
        outcome.seen.len(),
        1,
        "one request, no retry for another profile: {report}"
    );
    assert_eq!(
        outcome.seen[0].cookies,
        vec!["typed=1".to_owned()],
        "{report}"
    );
}

/// With no other profile to try, the retry does not run: one request, and the
/// program reports the challenge it got.
#[test]
fn a_challenge_with_no_profile_cookies_ends_after_one_request() {
    let home = tempfile::TempDir::new().unwrap();
    let outcome = run(&home, &[], |_| challenge());
    let report = outcome.describe();
    let starts: Vec<&Seen> = outcome
        .seen
        .iter()
        .filter(|r| r.path == "/private/start")
        .collect();
    assert_eq!(
        starts.len(),
        1,
        "no profile has cookies, so no retry: {report}"
    );
    assert!(starts[0].cookies.is_empty(), "{report}");
    let said = format!("{}{}", outcome.stdout, outcome.stderr).to_ascii_lowercase();
    assert!(
        said.contains("challenge"),
        "the challenge is reported: {report}"
    );
}

/// How many times the site saw `/private/start`.
fn starts(outcome: &Outcome) -> usize {
    outcome
        .seen
        .iter()
        .filter(|r| r.path == "/private/start")
        .count()
}

/// MIK-11463 A2.0: a challenged request that is not a plain GET or HEAD is not
/// sent again under another browser profile's cookies. A retry would run the
/// caller's POST (or a request with a body or custom headers) a second time,
/// as a second identity. The site challenges every request and two profiles
/// hold cookies, so a retry shows as a second request. The refusal to retry is
/// said once on stderr, with the reason.
#[test]
fn a_challenged_request_that_is_not_a_plain_get_is_sent_once() {
    // (arguments, the reason the note names, the method the site must record,
    // a body fragment, a header line): `None` where the case does not set one.
    type Case = (
        Vec<&'static str>,
        &'static str,
        Option<&'static str>,
        Option<&'static str>,
        Option<&'static str>,
    );
    let cases: [Case; 6] = [
        (vec!["-X", "POST"], "-X POST", Some("POST"), None, None),
        (vec!["-X", "PUT"], "-X PUT", Some("PUT"), None, None),
        (vec!["-X", "PATCH"], "-X PATCH", Some("PATCH"), None, None),
        (
            vec!["-X", "DELETE"],
            "-X DELETE",
            Some("DELETE"),
            None,
            None,
        ),
        // `--data` with no `-X` is a POST (MIK-11463 A1.9); before that change
        // it was a GET with a body.
        (
            vec!["--data", "a=b"],
            "--data",
            Some("POST"),
            Some("a=b"),
            None,
        ),
        (
            vec!["--add-header", "X-Test: 1"],
            "--add-header",
            None,
            None,
            Some("x-test: 1"),
        ),
    ];
    for (extra, reason, method, body, header) in cases {
        let home = home_with_two_profiles();
        let outcome = run(&home, &extra, |_| challenge());
        let report = outcome.describe();
        assert_eq!(starts(&outcome), 1, "{extra:?}: sent once: {report}");
        // The one request is the one that was asked for, not some other.
        let sent = outcome
            .seen
            .iter()
            .find(|r| r.path == "/private/start")
            .unwrap_or_else(|| panic!("{extra:?}: no request: {report}"));
        if let Some(method) = method {
            assert_eq!(sent.method, method, "{extra:?}: {report}");
        }
        if let Some(body) = body {
            assert!(sent.body.contains(body), "{extra:?}: body: {report}");
        }
        if let Some(header) = header {
            assert!(
                sent.headers.iter().any(|line| line.trim() == header),
                "{extra:?}: header: {report}"
            );
        }
        let said: Vec<&str> = outcome
            .stderr
            .lines()
            .filter(|line| line.contains("not retried"))
            .collect();
        assert_eq!(said.len(), 1, "{extra:?}: said once: {report}");
        assert!(said[0].contains(reason), "{extra:?}: names why: {report}");
    }
}

/// Guard (passes before and after): a challenged plain GET is still retried
/// under the other profile, as before, and says nothing about not retrying.
/// (At least two requests: how many profiles `auto` tries first depends on the
/// default browser of the machine, so the exact count is not pinned.)
#[test]
fn a_challenged_plain_get_is_still_retried_under_another_profile() {
    let home = home_with_two_profiles();
    let outcome = run(&home, &[], |_| challenge());
    let report = outcome.describe();
    assert!(starts(&outcome) >= 2, "the retry ran: {report}");
    assert!(!outcome.stderr.contains("not retried"), "{report}");
}

/// With no profile holding cookies there is nothing a retry could have done,
/// so a challenged POST says nothing about not retrying (guard: passes before
/// and after).
#[test]
fn a_challenged_post_with_no_profile_cookies_says_nothing_about_a_retry() {
    let home = tempfile::TempDir::new().unwrap();
    let outcome = run(&home, &["-X", "POST"], |_| challenge());
    let report = outcome.describe();
    assert_eq!(starts(&outcome), 1, "{report}");
    assert!(!outcome.stderr.contains("not retried"), "{report}");
}

/// The same gate through `nab task --action`, which runs its `api_call`
/// through `fetch_screened`, the other caller of the replay
/// (`maybe_fallback_cookie_profiles`): a challenged POST with a body reaches
/// the site once and says it was not retried. Needs the `task` feature.
#[cfg(feature = "task")]
#[test]
fn a_challenged_post_through_nab_task_is_sent_once() {
    use std::sync::{Arc, Mutex};
    let home = home_with_two_profiles();
    let log: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let record = Arc::clone(&log);
    let handler: common::bench::Handler = Arc::new(move |request: &str| {
        record.lock().unwrap().push(parse(request));
        challenge()
    });
    let bench = common::bench::Bench::with_handler(handler);
    let mut command = common::nab_in(&home);
    for var in common::bench::PROXY_ENV_VARS {
        command.env_remove(var);
    }
    let start = format!("http://{}/private/start", common::bench::ORIGIN_HOST);
    let action = format!(
        "{{\"kind\":\"api_call\",\"url\":\"{start}\",\"method\":\"POST\",\"body\":\"a=b\"}}"
    );
    let output = command
        .env("NAB_KEYCHAIN_INTERACTION", "never")
        .env("HTTP_PROXY", bench.url())
        .args(["task", "post a form", &start, "--action", &action])
        .timeout(std::time::Duration::from_secs(150))
        .output()
        .expect("run nab task");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let seen = log.lock().unwrap().clone();
    let reached = seen.iter().filter(|r| r.path == "/private/start").count();
    assert_eq!(reached, 1, "sent once: seen={seen:?} stderr={stderr}");
    // The one request is the POST with the body that was asked for, not a GET
    // the task path quietly sent instead.
    let sent = seen
        .iter()
        .find(|r| r.path == "/private/start")
        .expect("the request");
    assert_eq!(sent.method, "POST", "seen={seen:?} stderr={stderr}");
    assert!(sent.body.contains("a=b"), "seen={seen:?} stderr={stderr}");
    assert_eq!(
        stderr
            .lines()
            .filter(|line| line.contains("not retried"))
            .count(),
        1,
        "said once: {stderr}"
    );
}
