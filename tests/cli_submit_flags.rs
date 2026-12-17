//! MIK-11436: `nab submit` and `nab context` build a valid command line.
//!
//! `--field` and `--format` both claimed `-f`, and `nab context` declared the
//! global `-v/--verbose` a second time; a debug build panicked on the first.
//! Every request goes to a local proxy that stands in for the public site
//! (an IP literal, so no DNS and no network).

mod common;

use std::process::Output;
use std::sync::{Arc, Mutex};

use common::bench::{Bench, Handler, PROXY_ENV_VARS, http_bytes_response};

const FORM_URL: &str = "http://93.184.216.34/form";
const FORM: &str = r#"<html><body><form method="post" action="/post">
<input type="hidden" name="token" value="t0"><input name="email">
</form></body></html>"#;
const PAGE: &str = "<html><head><title>Fixture</title></head><body><h1>Hello fixture</h1>\
<p>A paragraph the context command converts.</p></body></html>";

/// A proxy that serves the form and the page, and records each POST body.
fn site(bodies: &Arc<Mutex<Vec<String>>>) -> Bench {
    let seen = Arc::clone(bodies);
    let handler: Handler = Arc::new(move |request| {
        let line = request.lines().next().unwrap_or_default();
        if line.starts_with("GET http://93.184.216.34/form ") {
            http_bytes_response("200 OK", Some("text/html"), FORM.as_bytes())
        } else if line.starts_with("GET http://93.184.216.34/page ") {
            http_bytes_response("200 OK", Some("text/html"), PAGE.as_bytes())
        } else if line.starts_with("POST http://93.184.216.34/post ") {
            let body = request.split("\r\n\r\n").nth(1).unwrap_or_default();
            seen.lock().unwrap().push(body.to_string());
            http_bytes_response("200 OK", Some("application/json"), br#"{"ok":true}"#)
        } else {
            http_bytes_response("404 Not Found", None, b"")
        }
    });
    Bench::with_handler(handler)
}

/// `nab` with `args`, its only network the proxy `bench`.
fn run(bench: &Bench, args: &[&str]) -> Output {
    let mut nab = common::nab();
    for var in PROXY_ENV_VARS {
        nab.env_remove(var);
    }
    nab.env("HTTP_PROXY", bench.url())
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn a_field_is_posted_and_short_f_still_selects_the_format() {
    let bodies = Arc::default();
    let bench = site(&bodies);
    let output = run(
        &bench,
        &[
            "submit",
            FORM_URL,
            "--cookies",
            "none",
            "--field",
            "email=ada",
            "-f",
            "json",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let posted = bodies.lock().unwrap().clone();
    assert_eq!(posted.len(), 1, "{posted:?}");
    // The whole body, field by field: the format value is not a form field.
    let mut pairs: Vec<&str> = posted[0].split('&').collect();
    pairs.sort_unstable();
    assert_eq!(pairs, ["email=ada", "token=t0"], "{posted:?}");
}

#[test]
fn short_f_is_the_format_and_refuses_a_value_that_is_not_one() {
    let bodies = Arc::default();
    let bench = site(&bodies);
    let output = run(&bench, &["submit", FORM_URL, "-f", "bogus"]);
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--format") && stderr.contains("bogus"),
        "{stderr}"
    );
    assert!(
        bench.requests().is_empty(),
        "a request was sent for a refused command line: {:?}",
        bench.requests()
    );
}

#[test]
fn context_with_the_global_verbose_flag_logs_what_the_quiet_default_hides() {
    let bodies = Arc::default();
    let bench = site(&bodies);
    let url = "http://93.184.216.34/page";
    let quiet = run(&bench, &["context", "--cookies", "none", url]);
    assert!(quiet.status.success(), "{quiet:?}");
    let verbose = run(&bench, &["context", "--cookies", "none", "-v", url]);
    assert!(verbose.status.success(), "{verbose:?}");
    // The bare level words: a coloured level has an escape code beside it.
    let level = |output: &Output| {
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        stderr.contains("INFO") || stderr.contains("DEBUG")
    };
    assert!(!level(&quiet), "{}", String::from_utf8_lossy(&quiet.stderr));
    assert!(
        level(&verbose),
        "{}",
        String::from_utf8_lossy(&verbose.stderr)
    );
    assert!(
        String::from_utf8_lossy(&verbose.stdout).contains("Hello fixture"),
        "{verbose:?}"
    );
}

// ── MIK-11437 S1: an option a command cannot honour yet is answered ─────────

/// What every interim answer says.
const NOT_YET: &str = "not supported by this command yet";

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn warnings(output: &Output) -> usize {
    stderr_of(output).matches(NOT_YET).count()
}

/// `nab login` stops at once when 1Password is missing; with `op` off the PATH
/// no test can reach a real vault.
fn run_login(bench: &Bench, args: &[&str]) -> Output {
    let empty = tempfile::tempdir().expect("an empty PATH directory");
    let mut nab = common::nab();
    for var in PROXY_ENV_VARS {
        nab.env_remove(var);
    }
    nab.env("HTTP_PROXY", bench.url())
        .env("PATH", empty.path())
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn submit_1password_is_refused_before_any_request() {
    for flag in ["--1password", "--op"] {
        let bench = site(&Arc::default());
        let output = run(&bench, &["submit", FORM_URL, flag]);
        assert!(!output.status.success(), "{flag}: {output:?}");
        assert_eq!(warnings(&output), 1, "{flag}: {}", stderr_of(&output));
        assert!(
            bench.requests().is_empty(),
            "{flag}: a request was sent: {:?}",
            bench.requests()
        );
    }
}

#[test]
fn submit_cookies_with_a_browser_name_warns_once_and_still_submits() {
    let bodies = Arc::default();
    let bench = site(&bodies);
    let output = run(
        &bench,
        &["submit", FORM_URL, "-c", "brave", "--field", "email=ada"],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(warnings(&output), 1, "{}", stderr_of(&output));
    assert!(stderr_of(&output).contains("--cookies"), "{output:?}");
    assert_eq!(bodies.lock().unwrap().len(), 1, "the form was not posted");
}

#[test]
fn submit_format_other_than_full_warns_once_and_still_submits() {
    let bodies = Arc::default();
    let bench = site(&bodies);
    let output = run(
        &bench,
        &["submit", FORM_URL, "--cookies", "none", "-f", "compact"],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(warnings(&output), 1, "{}", stderr_of(&output));
    assert!(stderr_of(&output).contains("--format"), "{output:?}");
    assert_eq!(bodies.lock().unwrap().len(), 1, "the form was not posted");
}

#[test]
fn submit_with_the_default_values_says_nothing() {
    for args in [
        &["submit", FORM_URL][..],
        &["submit", FORM_URL, "--cookies", "none", "--format", "full"],
    ] {
        let bodies = Arc::default();
        let bench = site(&bodies);
        let output = run(&bench, args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert_eq!(warnings(&output), 0, "{args:?}: {}", stderr_of(&output));
        assert_eq!(bodies.lock().unwrap().len(), 1, "{args:?}");
    }
}

/// What `cmd_login` itself says when it stops (1Password is not on the PATH):
/// the lines about 1Password, without the warnings in front of them.
fn login_error(output: &Output) -> String {
    stderr_of(output)
        .lines()
        .filter(|line| line.contains("1Password") || line.contains("op account add"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `login URL <option>` warns once, names the option, and then ends exactly
/// where `login URL` ends: the same `cmd_login` error and the same exit code.
fn login_option_warns_and_continues_unchanged(option: &[&str], named: &str) {
    let bench = site(&Arc::default());
    let base = run_login(&bench, &["login", FORM_URL]);
    let mut args = vec!["login", FORM_URL];
    args.extend_from_slice(option);
    let with = run_login(&bench, &args);
    assert_eq!(warnings(&base), 0, "{}", stderr_of(&base));
    assert_eq!(warnings(&with), 1, "{}", stderr_of(&with));
    assert!(stderr_of(&with).contains(named), "{}", stderr_of(&with));
    assert!(
        login_error(&base).contains("1Password CLI not available"),
        "login was not entered: {}",
        stderr_of(&base)
    );
    assert_eq!(login_error(&with), login_error(&base), "{args:?}");
    assert_eq!(with.status.code(), base.status.code(), "{args:?}");
}

#[test]
fn login_headers_warns_once_and_continues_unchanged() {
    login_option_warns_and_continues_unchanged(&["-H"], "--headers");
}

#[test]
fn login_format_other_than_full_warns_once_and_continues_unchanged() {
    login_option_warns_and_continues_unchanged(&["-f", "json"], "--format");
}

#[test]
fn login_with_the_default_values_says_nothing() {
    let bench = site(&Arc::default());
    let output = run_login(&bench, &["login", FORM_URL, "--format", "full"]);
    assert_eq!(warnings(&output), 0, "{}", stderr_of(&output));
    assert!(
        login_error(&output).contains("1Password CLI not available"),
        "login was not entered: {}",
        stderr_of(&output)
    );
}
