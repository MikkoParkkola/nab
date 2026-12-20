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
/// What the form's POST answers: a page whose text the output must carry.
const SUBMITTED: &str = "<html><body><p>submitted-ok</p></body></html>";
/// A form whose POST is answered in ISO-8859-1: one byte, 0xE9, is "é".
const LATIN_FORM_URL: &str = "http://93.184.216.34/form-latin";
const LATIN_FORM: &str = r#"<html><body><form method="post" action="/latin">
<input name="email">
</form></body></html>"#;
const LATIN_PAGE: &[u8] = b"<html><body><p>caf\xe9</p></body></html>";
/// A value the page chose for a hidden field: it must never reach an output.
const SECRET: &str = "csrf-secret-11437";
/// Forms that GET (the fields go into the URL), one answered by a page, one by
/// a reply no HTTP client can parse.
const GET_FORM_URL: &str = "http://93.184.216.34/form-get";
const GET_FORM: &str = r#"<html><body><form method="get" action="/search">
<input type="hidden" name="token" value="csrf-secret-11437"><input name="email">
</form></body></html>"#;
const BROKEN_FORM_URL: &str = "http://93.184.216.34/form-broken";
const BROKEN_FORM: &str = r#"<html><body><form method="get" action="/broken">
<input type="hidden" name="token" value="csrf-secret-11437"><input name="email">
</form></body></html>"#;
/// A form whose POST is answered 500, and one answered with a gzip body.
const FAIL_FORM_URL: &str = "http://93.184.216.34/form-fail";
const FAIL_FORM: &str = r#"<html><body><form method="post" action="/fail">
<input name="email"></form></body></html>"#;
const GZ_FORM_URL: &str = "http://93.184.216.34/form-gz";
const GZ_FORM: &str = r#"<html><body><form method="post" action="/gz">
<input name="email"></form></body></html>"#;
const GZ_PAGE: &str = "<html><body><p>gz-ok</p><p>a longer page, so that the compressed bytes and the \
decoded bytes differ: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa</p></body></html>";

/// A reply with a gzip body and its `Content-Encoding`.
fn gzip_response(body: &str) -> Vec<u8> {
    use std::io::Write as _;

    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(body.as_bytes()).unwrap();
    let gz = encoder.finish().unwrap();
    let mut reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        gz.len()
    )
    .into_bytes();
    reply.extend_from_slice(&gz);
    reply
}

/// A proxy that serves the form and the page, and records each POST body.
fn site(bodies: &Arc<Mutex<Vec<String>>>) -> Bench {
    let seen = Arc::clone(bodies);
    let handler: Handler = Arc::new(move |request| {
        let line = request.lines().next().unwrap_or_default();
        if line.starts_with("GET http://93.184.216.34/form ") {
            http_bytes_response("200 OK", Some("text/html"), FORM.as_bytes())
        } else if line.starts_with("GET http://93.184.216.34/form-get ") {
            http_bytes_response("200 OK", Some("text/html"), GET_FORM.as_bytes())
        } else if line.starts_with("GET http://93.184.216.34/search?") {
            http_bytes_response("200 OK", Some("text/html"), SUBMITTED.as_bytes())
        } else if line.starts_with("GET http://93.184.216.34/form-broken ") {
            http_bytes_response("200 OK", Some("text/html"), BROKEN_FORM.as_bytes())
        } else if line.starts_with("GET http://93.184.216.34/broken?") {
            b"this is not an HTTP reply\r\n\r\n".to_vec()
        } else if line.starts_with("GET http://93.184.216.34/form-fail ") {
            http_bytes_response("200 OK", Some("text/html"), FAIL_FORM.as_bytes())
        } else if line.starts_with("POST http://93.184.216.34/fail ") {
            http_bytes_response(
                "500 Internal Server Error",
                Some("text/html"),
                SUBMITTED.as_bytes(),
            )
        } else if line.starts_with("GET http://93.184.216.34/form-gz ") {
            http_bytes_response("200 OK", Some("text/html"), GZ_FORM.as_bytes())
        } else if line.starts_with("POST http://93.184.216.34/gz ") {
            gzip_response(GZ_PAGE)
        } else if line.starts_with("GET http://93.184.216.34/form-latin ") {
            http_bytes_response("200 OK", Some("text/html"), LATIN_FORM.as_bytes())
        } else if line.starts_with("POST http://93.184.216.34/latin ") {
            http_bytes_response("200 OK", Some("text/html; charset=ISO-8859-1"), LATIN_PAGE)
        } else if line.starts_with("GET http://93.184.216.34/page ") {
            http_bytes_response("200 OK", Some("text/html"), PAGE.as_bytes())
        } else if line.starts_with("POST http://93.184.216.34/post ") {
            let body = request.split("\r\n\r\n").nth(1).unwrap_or_default();
            seen.lock().unwrap().push(body.to_string());
            http_bytes_response("200 OK", Some("text/html"), SUBMITTED.as_bytes())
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

/// MIK-11437 S4.2: `nab submit` has no `--1password` (`--op`); the argument
/// parser refuses it like any option it does not have: exit 2, the option
/// named, no request sent.
#[test]
fn submit_refuses_the_removed_1password_option_like_any_other_missing_option() {
    for flag in ["--1password", "--op"] {
        let bench = site(&Arc::default());
        let output = run(&bench, &["submit", FORM_URL, flag]);
        let text = stderr_of(&output);
        assert_eq!(output.status.code(), Some(2), "{flag}: {text}");
        assert!(text.contains("unexpected argument"), "{flag}: {text}");
        assert!(text.contains(flag), "{flag}: {text}");
        assert!(
            bench.requests().is_empty(),
            "{flag}: a request was sent: {:?}",
            bench.requests()
        );
    }
}

/// MIK-11437 S2: `--cookies BROWSER` is honoured, so it no longer says "not
/// supported yet"; a browser with no profile to read means no cookies and the
/// form is still submitted.
#[test]
fn submit_cookies_with_a_browser_name_is_honoured_and_says_nothing() {
    let bodies = Arc::default();
    let bench = site(&bodies);
    let output = run(
        &bench,
        &["submit", FORM_URL, "-c", "brave", "--field", "email=ada"],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(warnings(&output), 0, "{}", stderr_of(&output));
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

/// MIK-11455 and MIK-11437 S4.2: `nab login` has no `--save-session` and no
/// `--headers` (`-H`); the argument parser refuses each like any unknown
/// option, names it, and no request is sent.
#[test]
fn login_refuses_the_removed_options_like_any_unknown_option() {
    for option in ["--save-session", "--headers", "-H"] {
        let bench = site(&Arc::default());
        let output = run_login(&bench, &["login", FORM_URL, option]);
        let text = stderr_of(&output);
        assert_eq!(output.status.code(), Some(2), "{option}: {text}");
        assert!(text.contains("unexpected argument"), "{option}: {text}");
        assert!(text.contains(option), "{option}: {text}");
        assert!(
            bench.requests().is_empty(),
            "{option}: a request was sent: {:?}",
            bench.requests()
        );
    }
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

// ── MIK-11437 S3: `nab submit --format` means what `nab fetch --format` means ──

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// `nab submit` of the fixture form with `extra` after the fixed arguments.
fn submit_with(extra: &[&str]) -> Output {
    let bench = site(&Arc::default());
    let mut args = vec!["submit", FORM_URL, "--cookies", "none"];
    args.extend_from_slice(extra);
    run(&bench, &args)
}

#[test]
fn submit_format_full_prints_the_progress_lines_and_the_page_on_stdout() {
    let output = submit_with(&["--format", "full"]);
    assert!(output.status.success(), "{output:?}");
    let stdout = stdout_of(&output);
    assert!(
        stdout.contains("Fetching form page: http://93.184.216.34/form"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Submitting to: http://93.184.216.34/post"),
        "{stdout}"
    );
    assert!(stdout.contains("submitted-ok"), "{stdout}");
    assert_eq!(warnings(&output), 0, "{}", stderr_of(&output));
}

/// `STATUS SIZEB TIMEms`, the line `nab fetch -f compact` prints first.
fn is_compact_line(line: &str) -> bool {
    let parts: Vec<&str> = line.split_whitespace().collect();
    let [status, size, time] = parts[..] else {
        return false;
    };
    let number = |text: &str, suffix: &str| {
        text.strip_suffix(suffix)
            .is_some_and(|digits| !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()))
    };
    number(status, "") && number(size, "B") && number(time, "ms")
}

#[test]
fn submit_format_compact_prints_the_status_line_then_the_body() {
    let output = submit_with(&["--format", "compact"]);
    assert!(output.status.success(), "{output:?}");
    let stdout = stdout_of(&output);
    let first = stdout.lines().next().unwrap_or_default();
    assert!(is_compact_line(first), "first line: {first:?} in {stdout}");
    assert!(first.starts_with("200 "), "{first}");
    // The size is the response's byte count, as `nab fetch` prints it.
    assert_eq!(
        first.split_whitespace().nth(1),
        Some(format!("{}B", SUBMITTED.len()).as_str()),
        "{first}"
    );
    assert!(stdout.contains("submitted-ok"), "{stdout}");
    assert!(
        !stdout.contains("Fetching form page") && !stdout.contains("Submitting to"),
        "progress lines are on stdout: {stdout}"
    );
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("Submitting to: http://93.184.216.34/post"),
        "{stderr}"
    );
    assert_eq!(warnings(&output), 0, "{stderr}");
}

#[test]
fn submit_format_json_prints_one_object_and_nothing_else() {
    let output = submit_with(&["--format", "json"]);
    assert!(output.status.success(), "{output:?}");
    let stdout = stdout_of(&output);
    assert_eq!(stdout.trim_end().lines().count(), 1, "{stdout}");
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).expect("one JSON object");
    let mut keys: Vec<&str> = json
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["content_type", "elapsed_ms", "markdown", "status", "url"],
        "{stdout}"
    );
    assert_eq!(json["status"], 200, "{stdout}");
    assert_eq!(json["url"], "http://93.184.216.34/post", "{stdout}");
    assert_eq!(json["content_type"], "text/html", "{stdout}");
    assert!(json["elapsed_ms"].as_f64().is_some(), "{stdout}");
    assert!(
        json["markdown"]
            .as_str()
            .is_some_and(|text| text.contains("submitted-ok")),
        "{stdout}"
    );
    let stderr = stderr_of(&output);
    assert!(stderr.contains("Fetching form page"), "{stderr}");
    assert_eq!(warnings(&output), 0, "{stderr}");
}

#[test]
fn submit_headers_go_to_stderr_in_compact_and_json_and_stay_on_stdout_in_full() {
    for (format, on_stderr) in [("compact", true), ("json", true), ("full", false)] {
        let output = submit_with(&["--format", format, "-H"]);
        assert!(output.status.success(), "{format}: {output:?}");
        let (stdout, stderr) = (stdout_of(&output), stderr_of(&output));
        assert_eq!(
            stderr.contains("Response Headers:"),
            on_stderr,
            "{format}: {stderr}"
        );
        assert_eq!(
            stdout.contains("Response Headers:"),
            !on_stderr,
            "{format}: {stdout}"
        );
        // The header values go where the heading goes, and nowhere else.
        assert_eq!(
            stderr.contains("content-type: text/html"),
            on_stderr,
            "{format}: {stderr}"
        );
        assert_eq!(
            stdout.contains("content-type: text/html"),
            !on_stderr,
            "{format}: {stdout}"
        );
    }
}

/// A page the server declares as ISO-8859-1 is decoded by that charset in the
/// default format (it was before `--format` was honoured, and must stay so).
#[test]
fn submit_decodes_the_page_by_the_charset_the_server_names() {
    let bench = site(&Arc::default());
    let output = run(&bench, &["submit", LATIN_FORM_URL, "--cookies", "none"]);
    assert!(output.status.success(), "{output:?}");
    let stdout = stdout_of(&output);
    assert!(stdout.contains("café"), "{stdout}");
    assert!(!stdout.contains('\u{fffd}'), "{stdout}");
}

/// The size in the compact line is the downloaded bytes (37 for this page),
/// not the length of the decoded text (38).
#[test]
fn submit_format_compact_counts_the_downloaded_bytes_of_a_latin_page() {
    let bench = site(&Arc::default());
    let output = run(
        &bench,
        &[
            "submit",
            LATIN_FORM_URL,
            "--cookies",
            "none",
            "--format",
            "compact",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let stdout = stdout_of(&output);
    let first = stdout.lines().next().unwrap_or_default();
    assert_eq!(
        first.split_whitespace().nth(1),
        Some(format!("{}B", LATIN_PAGE.len()).as_str()),
        "{first}"
    );
    assert!(stdout.contains("café"), "{stdout}");
}

// ── What a GET form's URL carries: the page's hidden values ─────────────────

/// A form that GETs puts its fields in the URL, hidden ones included. The JSON
/// `url` is the form's action as the page gave it (as `nab fetch --format json`
/// carries the requested URL), and no output prints the values.
#[test]
fn submit_json_url_is_the_form_action_and_no_output_carries_a_get_forms_values() {
    for format in ["full", "compact", "json"] {
        let bench = site(&Arc::default());
        let output = run(
            &bench,
            &[
                "submit",
                GET_FORM_URL,
                "--cookies",
                "none",
                "--format",
                format,
                "-H",
            ],
        );
        assert!(output.status.success(), "{format}: {output:?}");
        let (stdout, stderr) = (stdout_of(&output), stderr_of(&output));
        assert!(
            !stdout.contains(SECRET) && !stderr.contains(SECRET),
            "{format}: stdout {stdout} stderr {stderr}"
        );
        assert!(
            bench
                .requests()
                .iter()
                .any(|line| line.contains("/search?") && line.contains(SECRET)),
            "{format}: the form values never went into the GET URL: {:?}",
            bench.requests()
        );
        if format == "json" {
            let json: serde_json::Value =
                serde_json::from_str(stdout.trim()).expect("one JSON object");
            assert_eq!(json["url"], "http://93.184.216.34/search", "{stdout}");
        }
    }
}

/// A failed GET submit names the form's action and not the URL with the fields.
#[test]
fn a_failed_get_submit_error_does_not_carry_the_forms_values() {
    let bench = site(&Arc::default());
    let output = run(&bench, &["submit", BROKEN_FORM_URL, "--cookies", "none"]);
    assert!(!output.status.success(), "{output:?}");
    let (stdout, stderr) = (stdout_of(&output), stderr_of(&output));
    assert!(
        !stdout.contains(SECRET) && !stderr.contains(SECRET),
        "stdout {stdout} stderr {stderr}"
    );
    // The origin only (MIK-11395 S6b): the action's path is not printed either.
    assert!(stderr.contains("http://93.184.216.34"), "{stderr}");
}

// ── An error status, and a compressed page ─────────────────────────────────

#[test]
fn submit_prints_an_error_status_in_compact_and_json() {
    let bench = site(&Arc::default());
    let compact = run(
        &bench,
        &[
            "submit",
            FAIL_FORM_URL,
            "--cookies",
            "none",
            "-f",
            "compact",
        ],
    );
    assert!(compact.status.success(), "{compact:?}");
    let stdout = stdout_of(&compact);
    let first = stdout.lines().next().unwrap_or_default();
    assert!(
        is_compact_line(first) && first.starts_with("500 "),
        "{first}"
    );

    let json = run(
        &bench,
        &["submit", FAIL_FORM_URL, "--cookies", "none", "-f", "json"],
    );
    assert!(json.status.success(), "{json:?}");
    let value: serde_json::Value =
        serde_json::from_str(stdout_of(&json).trim()).expect("one JSON object");
    assert_eq!(value["status"], 500, "{value}");
}

/// A gzip page: the page text comes out right, and the compact size counts the
/// body after the client undid the encoding, the number `nab fetch` prints for
/// a compressed page (`read_body_capped` reads decoded bytes).
#[test]
fn submit_format_compact_counts_a_compressed_page_after_decoding() {
    let bench = site(&Arc::default());
    let output = run(
        &bench,
        &[
            "submit",
            GZ_FORM_URL,
            "--cookies",
            "none",
            "--format",
            "compact",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let stdout = stdout_of(&output);
    let first = stdout.lines().next().unwrap_or_default();
    assert!(stdout.contains("gz-ok"), "{stdout}");
    assert_eq!(
        first.split_whitespace().nth(1),
        Some(format!("{}B", GZ_PAGE.len()).as_str()),
        "{first}"
    );
}
