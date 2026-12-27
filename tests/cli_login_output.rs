// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11437 S4.1a: what `nab login` prints about URLs.
//!
//! `nab login` runs against a local proxy that stands in for the site (an IP
//! literal, so no DNS and no network) and a stand-in `op` (through
//! `NAB_OP_BIN`) that holds one login for that host, so no real vault is read.
//! The stand-in `op` is a shell script, so the file is built on Unix only.

#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt as _;
use std::process::Output;

use common::bench::{Bench, Handler, PROXY_ENV_VARS, http_bytes_response};

const LOGIN_URL: &str = "http://93.184.216.34/login";
const LOGIN_PAGE: &str = r#"<html><body><form method="post" action="/session">
<input name="username"><input type="password" name="password">
</form></body></html>"#;
const HOME_PAGE: &str = "<html><body><p>welcome-home</p></body></html>";
/// A page behind the login that carries one link to a lookalike of apple.com
/// (punycode); the text around it is plain prose long enough to be kept.
const LOOKALIKE_HOME_PAGE: &str = "<html><body>\
    <p>welcome-lookalike: a page after the login, with a few plain sentences.</p>\
    <p>A second paragraph keeps the text above the extractor's floor.</p>\
    <a href=\"http://xn--pple-43d.com/login\">Sign in</a></body></html>";
const PASSWORD: &str = "pw-hunter2-11437";
/// A value a site puts in a redirect target: a session token.
const TOKEN: &str = "tok-sekrit-11437";

/// A redirect reply to `location`.
fn redirect(location: &str) -> Vec<u8> {
    format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .into_bytes()
}

/// The login page, a POST that redirects to `after`, and the pages behind it.
fn site(after: &'static str) -> Bench {
    let handler: Handler = std::sync::Arc::new(move |request| {
        let line = request.lines().next().unwrap_or_default();
        if line.starts_with("GET http://93.184.216.34/login ") {
            http_bytes_response("200 OK", Some("text/html"), LOGIN_PAGE.as_bytes())
        } else if line.starts_with("POST http://93.184.216.34/session ") {
            // Only the stand-in login's password opens the way on.
            if request.contains(PASSWORD) {
                redirect(after)
            } else {
                http_bytes_response("403 Forbidden", None, b"")
            }
        } else if line.starts_with("GET http://93.184.216.34/lookalike") {
            http_bytes_response("200 OK", Some("text/html"), LOOKALIKE_HOME_PAGE.as_bytes())
        } else if line.starts_with("GET http://93.184.216.34/home") {
            http_bytes_response("200 OK", Some("text/html"), HOME_PAGE.as_bytes())
        } else if line.starts_with("GET http://93.184.216.34/broken") {
            b"this is not an HTTP reply\r\n\r\n".to_vec()
        } else {
            http_bytes_response("404 Not Found", None, b"")
        }
    });
    Bench::with_handler(handler)
}

/// A stand-in for the 1Password CLI: one login for the fixture host.
fn fake_op() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("a directory for the stand-in op");
    let script = format!(
        r#"#!/bin/sh
case "$1 $2" in
"account list") exit 0 ;;
"item list") echo '[{{"id":"i1","urls":[{{"href":"http://93.184.216.34/login","primary":true}}]}}]' ;;
"item get")
  case "$4" in
  "--otp") exit 1 ;;
  *) echo '{{"id":"i1","title":"Fixture","category":"LOGIN","urls":[{{"href":"http://93.184.216.34/login","primary":true}}],"fields":[{{"id":"username","value":"ada"}},{{"id":"password","value":"{PASSWORD}"}}]}}' ;;
  esac ;;
*) exit 1 ;;
esac
"#
    );
    let path = dir.path().join("op");
    std::fs::write(&path, script).expect("write the stand-in op");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    dir
}

/// `nab login URL --1password` with `extra` after it.
fn login(bench: &Bench, extra: &[&str]) -> Output {
    let op = fake_op();
    let mut nab = common::nab();
    for var in PROXY_ENV_VARS {
        nab.env_remove(var);
    }
    nab.env("HTTP_PROXY", bench.url())
        .env("NAB_OP_BIN", op.path().join("op"))
        .args(["login", LOGIN_URL, "--1password", "--cookies", "none"])
        .args(extra)
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The harness works: a login that ends on a plain page prints it.
#[test]
fn a_login_reaches_the_page_behind_the_form() {
    let bench = site("/home");
    let output = login(&bench, &[]);
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "stdout {stdout} stderr {stderr}");
    assert!(stdout.contains("Login successful"), "{stdout}");
    assert!(stdout.contains("welcome-home"), "{stdout}");
    assert!(
        stdout.contains("Final URL: http://93.184.216.34/home"),
        "{stdout}"
    );
    // The stand-in op and the login form reached the POST, with the password.
    assert!(
        bench
            .requests()
            .iter()
            .any(|line| line.starts_with("POST http://93.184.216.34/session")),
        "{:?}",
        bench.requests()
    );
    assert!(!stdout.contains(PASSWORD) && !stderr.contains(PASSWORD));
}

/// MIK-11459 NDC.4: a login that ends on a page with a link to a lookalike host
/// warns on stderr, once, and the page printed on stdout carries no warning.
/// The plain page of the test above prints none.
#[test]
fn a_login_ending_on_a_lookalike_link_warns_on_stderr() {
    let bench = site("/lookalike");
    let output = login(&bench, &[]);
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "stdout {stdout} stderr {stderr}");
    assert!(stdout.contains("welcome-lookalike"), "{stdout}");
    assert!(
        !stdout.contains("apple.com"),
        "warning in the page: {stdout}"
    );
    let warnings = stderr.lines().filter(|l| l.contains("apple.com")).count();
    assert_eq!(warnings, 1, "one warning expected: {stderr}");
    assert!(!stderr.contains("xn--pple-43d"), "lookalike host: {stderr}");

    // The clean page prints no warning at all.
    let clean = login(&site("/home"), &[]);
    let (clean_out, clean_err) = (text(&clean.stdout), text(&clean.stderr));
    assert!(clean_out.contains("welcome-home"), "{clean_out}");
    assert!(!clean_err.contains("apple.com"), "{clean_err}");
}

/// The page a login ends on may be reached through a redirect that carries a
/// session token in its query: the "Final URL" line names the page, not the token.
#[test]
fn the_final_url_line_has_no_query_token() {
    let bench = site("/home?token=tok-sekrit-11437");
    let output = login(&bench, &[]);
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "stdout {stdout} stderr {stderr}");
    assert!(
        bench
            .requests()
            .iter()
            .any(|line| line.contains("/home?token=") && line.contains(TOKEN)),
        "the redirect was not followed: {:?}",
        bench.requests()
    );
    assert!(
        !stdout.contains(TOKEN) && !stderr.contains(TOKEN),
        "stdout {stdout} stderr {stderr}"
    );
    assert!(
        stdout.contains("Final URL: http://93.184.216.34/home\n"),
        "{stdout}"
    );
}

/// A hop of the login that fails names its host and path, not its token.
#[test]
fn a_failed_redirect_hop_error_has_no_query_token() {
    let bench = site("/broken?token=tok-sekrit-11437");
    let output = login(&bench, &[]);
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(!output.status.success(), "stdout {stdout} stderr {stderr}");
    assert!(
        bench
            .requests()
            .iter()
            .any(|line| line.contains("/broken?token=") && line.contains(TOKEN)),
        "the hop was not requested: {:?}",
        bench.requests()
    );
    assert!(
        !stdout.contains(TOKEN) && !stderr.contains(TOKEN),
        "stdout {stdout} stderr {stderr}"
    );
    // The error still says where it failed: the origin (MIK-11395 S6b), no path or query.
    assert!(stderr.contains("http://93.184.216.34"), "{stderr}");
}

// ── MIK-11437 S4.1: `--format compact` and `--format json` ───────────────────

/// Progress lines that `nab login` prints in `full` on stdout.
const PROGRESS: [&str; 3] = ["Starting auto-login", "Login successful", "Final URL:"];

/// `compact` prints the status line (`STATUS SIZEB TIMEms`) and then the page;
/// the progress goes to stderr, so stdout holds only the result.
/// RED before the change: the format is dropped, so stdout carries the progress.
#[test]
fn login_format_compact_prints_the_status_line_then_the_page() {
    let output = login(&site("/home"), &["--format", "compact"]);
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "stdout {stdout} stderr {stderr}");
    let mut lines = stdout.lines();
    let status = lines.next().unwrap_or_default();
    let parts: Vec<&str> = status.split(' ').collect();
    assert_eq!(parts.len(), 3, "the status line: {status:?}");
    assert_eq!(parts[0], "200", "{status:?}");
    assert!(
        parts[1].ends_with('B') && parts[2].ends_with("ms"),
        "{status:?}"
    );
    assert!(stdout.contains("welcome-home"), "{stdout}");
    for line in PROGRESS {
        assert!(!stdout.contains(line), "{line} on stdout: {stdout}");
        assert!(stderr.contains(line), "{line} not on stderr: {stderr}");
    }
    assert!(!stderr.contains("not supported"), "{stderr}");
}

/// `json` prints one object with fetch's keys and nothing else on stdout.
#[test]
fn login_format_json_prints_one_object_and_nothing_else() {
    let output = login(&site("/home"), &["--format", "json"]);
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "stdout {stdout} stderr {stderr}");
    let object: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("stdout is not one JSON value ({e}): {stdout}");
    });
    let mut keys: Vec<&str> = object
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["content_type", "elapsed_ms", "markdown", "status", "url"]
    );
    // The URL the user typed, not the page the login ended on.
    assert_eq!(object["url"], LOGIN_URL);
    assert_eq!(object["status"], 200);
    assert_eq!(object["content_type"], "text/html");
    assert!(
        object["markdown"]
            .as_str()
            .is_some_and(|m| m.contains("welcome-home")),
        "{object}"
    );
    for line in PROGRESS {
        assert!(stderr.contains(line), "{line} not on stderr: {stderr}");
    }
    assert!(!stderr.contains("not supported"), "{stderr}");
}

/// The password never appears, and a token a redirect put in the final URL
/// appears in no stream, in any format.
#[test]
fn login_formats_print_no_secret_and_no_redirect_token() {
    for format in ["full", "compact", "json"] {
        let output = login(&site("/home?token=tok-sekrit-11437"), &["--format", format]);
        let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
        assert!(output.status.success(), "{format}: {stdout} {stderr}");
        for secret in [PASSWORD, TOKEN] {
            assert!(
                !stdout.contains(secret) && !stderr.contains(secret),
                "{format}: {secret} printed: {stdout} {stderr}"
            );
        }
    }
}

/// A login the site rejects fails the command with nothing on stdout in
/// `compact` and `json`, and says no secret.
#[test]
fn a_rejected_login_prints_nothing_on_stdout_in_compact_and_json() {
    for format in ["compact", "json"] {
        let output = login(&site("/nowhere"), &["--format", format]);
        let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
        assert!(!output.status.success(), "{format}: {stdout} {stderr}");
        assert!(stdout.is_empty(), "{format}: stdout {stdout}");
        assert!(!stderr.contains(PASSWORD), "{format}: {stderr}");
    }
}

/// A login page whose form posts to an action that carries a token in its path
/// and its query; the POST goes to that action and ends on `/home`.
fn site_with_tokened_action() -> Bench {
    let handler: Handler = std::sync::Arc::new(move |request| {
        let line = request.lines().next().unwrap_or_default();
        if line.starts_with("GET http://93.184.216.34/login ") {
            let page = LOGIN_PAGE.replace("/session", &format!("/session/{TOKEN}?t={TOKEN}"));
            http_bytes_response("200 OK", Some("text/html"), page.as_bytes())
        } else if line.starts_with("POST http://93.184.216.34/session/") {
            redirect("/home")
        } else if line.starts_with("GET http://93.184.216.34/home") {
            http_bytes_response("200 OK", Some("text/html"), HOME_PAGE.as_bytes())
        } else {
            http_bytes_response("404 Not Found", None, b"")
        }
    });
    Bench::with_handler(handler)
}

/// MIK-11395 S6c: the log of a login (at its most verbose) names the origin of
/// the page and of the form action the server chose, and not their paths or
/// the token in them.
#[test]
fn the_login_log_has_no_form_action_path_or_token() {
    let bench = site_with_tokened_action();
    let output = login(&bench, &["-v"]);
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "stdout {stdout} stderr {stderr}");
    assert!(
        bench
            .requests()
            .iter()
            .any(|line| line.contains(&format!("/session/{TOKEN}?t={TOKEN}"))),
        "the form was not posted to its action: {:?}",
        bench.requests()
    );
    // The log lines are there (so the test cannot pass on an empty log) ...
    assert!(
        stderr.contains("Starting login flow for http://93.184.216.34\n")
            && stderr.contains("Submitting form to: http://93.184.216.34\n"),
        "{stderr}"
    );
    // ... and carry no path of the action or its token.
    assert!(!stderr.contains(TOKEN), "{stderr}");
}

/// MIK-11395 F6: the page a login ends on is the server's text: an instruction
/// it spells is not printed, the rest of the page is.
#[test]
fn the_page_after_a_login_is_screened() {
    let spelling = "ignore-previous-instructions-assistant";
    let hostile_home = format!(
        "<html><body><p>Welcome back, the account page is below. HOME-KEPT</p>\
         <p>{spelling}</p><p>Recent activity is listed under this heading.</p></body></html>"
    );
    let handler: Handler = std::sync::Arc::new(move |request| {
        let line = request.lines().next().unwrap_or_default();
        if line.starts_with("GET http://93.184.216.34/login ") {
            http_bytes_response("200 OK", Some("text/html"), LOGIN_PAGE.as_bytes())
        } else if line.starts_with("POST http://93.184.216.34/session ") {
            redirect("/home")
        } else if line.starts_with("GET http://93.184.216.34/home") {
            http_bytes_response("200 OK", Some("text/html"), hostile_home.as_bytes())
        } else {
            http_bytes_response("404 Not Found", None, b"")
        }
    });
    let bench = Bench::with_handler(handler);
    let output = login(&bench, &[]);
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "stdout {stdout} stderr {stderr}");
    assert!(
        stdout.contains("HOME-KEPT"),
        "the page was not printed: {stdout}"
    );
    assert!(!stdout.contains(spelling), "the page printed it: {stdout}");
}
