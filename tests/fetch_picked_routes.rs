// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11463 part A1: the routes the user picks (`--render`, `--render-dom`,
//! `--batch`) say what they do with each option. A request-shape or cookie
//! option a picked browser route cannot honour is refused before any request,
//! naming the option and the route; the other ignored options are named once on
//! stderr; `--links` with `--format json` is named once where the JSON has no
//! list. Nothing here needs a browser: every refusal happens before one is
//! contacted, and a counting listener stands in for the browser endpoint.

mod common;

use std::fs;
use std::net::TcpListener;
use std::time::Duration;

use common::bench::{Bench, ORIGIN_URL, Route};
use common::nab;

/// A listener standing in for the CDP endpoint, never accepted from: a client
/// that connects to it shows up in `connected`.
struct FakeCdp {
    listener: TcpListener,
}

impl FakeCdp {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        listener.set_nonblocking(true).expect("nonblocking");
        Self { listener }
    }

    fn port(&self) -> u16 {
        self.listener.local_addr().expect("address").port()
    }

    fn url(&self) -> String {
        format!("ws://127.0.0.1:{}/devtools/browser/none", self.port())
    }

    /// Whether a client connected. A connection waits in the backlog until
    /// accepted; only an empty backlog (`WouldBlock`) means "no contact".
    fn connected(&self) -> bool {
        loop {
            match self.listener.accept() {
                Ok(_) => return true,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return false,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => panic!("the stand-in browser endpoint failed: {error}"),
            }
        }
    }
}

const PROXY_VARS: [&str; 6] = [
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "https_proxy",
    "http_proxy",
    "all_proxy",
];

/// A `nab` command with no proxy variable, no telemetry heartbeat, the loopback
/// bench admitted as a target (so a request to it is observable) and the
/// stand-in browser endpoint reachable by both browser routes: `--render`
/// reads the WebSocket address, `--render-dom` the port.
fn clean_command(cdp: &FakeCdp) -> common::Nab {
    let mut command = nab();
    for name in PROXY_VARS {
        command.env_remove(name);
    }
    command
        .env("NAB_BROWSER_CDP_WS", cdp.url())
        .env("NAB_BROWSER_CDP_PORT", cdp.port().to_string())
        .env("NAB_NO_TELEMETRY", "1")
        .env("NAB_SSRF_ALLOW_PRIVATE", "1")
        .timeout(Duration::from_secs(60));
    command
}

/// Runs `nab fetch <route flags> <extra> <bench target>` and returns stderr,
/// checking that the run failed with an ordinary exit code and that neither
/// the target nor the browser endpoint was contacted.
fn refused(route: &[&str], extra: &[&str]) -> String {
    let cdp = FakeCdp::start();
    let bench = Bench::routed(vec![Route::html("/page", "<html><body>x</body></html>")]);
    let output = clean_command(&cdp)
        .arg("fetch")
        .args(route)
        .args(extra)
        .arg(format!("{}/page", bench.url()))
        .output()
        .expect("nab runs");
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.code().is_some_and(|code| code != 0),
        "{route:?} {extra:?}: {text}"
    );
    assert!(
        bench.requests().is_empty(),
        "{route:?} {extra:?}: the target was contacted: {:?}",
        bench.requests()
    );
    assert!(
        !cdp.connected(),
        "{route:?} {extra:?}: the browser endpoint was contacted: {text}"
    );
    text
}

/// One whole refusal line names the option and the route (as a word: `--render`
/// is not matched inside `--render-dom`) and says it came first.
fn assert_refusal_names(text: &str, option: &str, route: &str) {
    let route_word = format!("{route} ");
    assert!(
        text.lines().any(|line| line.contains(option)
            && line.contains(&route_word)
            && line.contains("before any request")),
        "no one refusal line names {option} and {route}: {text}"
    );
}

/// One test per refused (route, option), so a failure on one does not hide
/// the others.
macro_rules! refusal_test {
    ($name:ident, $route:literal, [$($arg:literal),+]) => {
        #[test]
        fn $name() {
            let extra = [$($arg),+];
            let text = refused(&[$route], &extra);
            assert_refusal_names(&text, extra[0], $route);
        }
    };
}

refusal_test!(render_refuses_a_method, "--render", ["--method", "POST"]);
refusal_test!(render_refuses_data, "--render", ["--data", "a=b"]);
refusal_test!(
    render_refuses_an_added_header,
    "--render",
    ["--add-header", "X-Test: 1"]
);
refusal_test!(
    render_refuses_a_named_cookie_source,
    "--render",
    ["--cookies", "firefox"]
);
refusal_test!(
    render_dom_refuses_a_method,
    "--render-dom",
    ["--method", "POST"]
);
refusal_test!(render_dom_refuses_data, "--render-dom", ["--data", "a=b"]);
refusal_test!(
    render_dom_refuses_an_added_header,
    "--render-dom",
    ["--add-header", "X-Test: 1"]
);
refusal_test!(
    render_dom_refuses_no_cookies,
    "--render-dom",
    ["--cookies", "none"]
);
// An explicit do-not-follow must not be overridden by a page load, which
// follows redirects.
refusal_test!(render_refuses_no_redirect, "--render", ["--no-redirect"]);
refusal_test!(
    render_dom_refuses_no_redirect,
    "--render-dom",
    ["--no-redirect"]
);

/// An explicit `--render-dom` on an X Article address meets the same table: the
/// article route is a render too, so a refused option is refused there before
/// the browser is asked (and before the build's feature is mentioned).
#[test]
fn render_dom_on_an_x_article_refuses_what_it_cannot_honour() {
    let cdp = FakeCdp::start();
    let output = clean_command(&cdp)
        .args([
            "fetch",
            "--render-dom",
            "--no-redirect",
            "https://x.com/i/article/1234567890",
        ])
        .output()
        .expect("nab runs");
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.code().is_some_and(|code| code != 0), "{text}");
    assert_refusal_names(&text, "--no-redirect", "--render-dom");
    assert!(
        !cdp.connected(),
        "the browser endpoint was contacted: {text}"
    );
}

/// An option the article route refuses on its own is not also reported as
/// "not used" by the table: one diagnostic per option.
#[test]
fn render_dom_on_an_x_article_does_not_call_a_refused_option_unused() {
    let cdp = FakeCdp::start();
    let output = clean_command(&cdp)
        .args([
            "fetch",
            "--render-dom",
            "--headers",
            "https://x.com/i/article/1234567890",
        ])
        .output()
        .expect("nab runs");
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!text.contains("does not use"), "{text}");
}

/// Runs a picked route that must go ahead: it checks the stand-in browser
/// endpoint WAS contacted (so the run was not cut short by an unrelated early
/// exit) and returns stderr. The endpoint never answers the handshake, so the
/// run ends by its own failure or the 8 s limit.
fn proceeds(route: &[&str], extra: &[&str]) -> String {
    let cdp = FakeCdp::start();
    let assert = clean_command(&cdp)
        .arg("fetch")
        .args(route)
        .args(extra)
        .arg("http://93.184.216.34/page")
        .timeout(Duration::from_secs(8))
        .assert();
    let text = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();
    assert!(
        cdp.connected(),
        "{route:?} {extra:?}: the browser was never contacted: {text}"
    );
    text
}

/// `--render --cookies none` is honoured, not refused (the render then sends
/// no cookie: proved against a real Chrome in `tests/render_no_cookies_chrome.rs`).
/// Here: it goes ahead to the browser, and prints no refusal. Red on main only
/// in the Chrome test; passes before and after here.
#[test]
fn render_goes_ahead_with_cookies_none() {
    let text = proceeds(&["--render"], &["--cookies", "none"]);
    assert!(!text.contains("before any request"), "{text}");
}

/// `--method GET` and `--cookies auto` spelled out are the defaults: they
/// decide nothing (guard: passes before and after).
#[test]
fn a_spelled_out_default_is_not_an_ignored_option() {
    let text = proceeds(&["--render"], &["--method", "GET", "--cookies", "auto"]);
    assert!(!text.contains("before any request"), "{text}");
    assert!(!text.contains("does not use"), "{text}");
}

/// The ignored-option note: `--render --headers` still renders (the browser
/// is contacted, checked by `proceeds`) and names `--headers` once. Limit: the
/// test sees stderr after the run, so "printed before the work" is by design,
/// not observed.
#[test]
fn render_names_an_option_it_does_not_use_once_and_still_renders() {
    let text = proceeds(&["--render"], &["--headers"]);
    assert_eq!(text.matches("does not use").count(), 1, "{text}");
    assert!(text.contains("--render does not use --headers"), "{text}");
}

#[test]
fn render_with_no_ignored_option_prints_no_note() {
    let text = proceeds(&["--render"], &[]);
    assert!(!text.contains("does not use"), "{text}");
}

/// A batch uses `--add-header` (no note, and the header is sent on both
/// requests) and does not use `--headers` (one note for the whole run, not one
/// per URL).
#[test]
fn batch_names_an_unused_option_once_per_run_and_never_a_used_one() {
    let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> = std::sync::Arc::default();
    let log = std::sync::Arc::clone(&seen);
    let bench = Bench::with_handler(std::sync::Arc::new(move |request: &str| {
        log.lock().unwrap().push(request.to_owned());
        common::bench::http_bytes_response(
            "200 OK",
            Some("text/html"),
            b"<html><body><p>A page with enough words to be read as a page.</p></body></html>",
        )
    }));
    let dir = tempfile::tempdir().expect("temp dir");
    let list = dir.path().join("urls.txt");
    fs::write(&list, format!("{ORIGIN_URL}/a\n{ORIGIN_URL}/b\n")).expect("write batch file");
    // The bench is the explicit proxy for a public-address origin: loopback is
    // blocked as a target whatever the private-address setting says.
    let mut command = nab();
    for name in PROXY_VARS {
        command.env_remove(name);
    }
    let output = command
        .env("NAB_NO_TELEMETRY", "1")
        .args(["fetch", "--cookies", "none", "--no-save", "--batch"])
        .arg(&list)
        .args(["--proxy", &bench.url()])
        .args(["--add-header", "X-Test: 1", "--headers"])
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs");
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{text}");
    let requests = seen.lock().unwrap().clone();
    for path in ["/a", "/b"] {
        let request = requests
            .iter()
            .find(|request| {
                request
                    .lines()
                    .next()
                    .is_some_and(|line| line.contains(&format!("{ORIGIN_URL}{path} ")))
            })
            .unwrap_or_else(|| panic!("no request for {path}: {requests:?}"));
        assert!(
            request.to_ascii_lowercase().contains("x-test: 1"),
            "{request}"
        );
    }
    assert_eq!(text.matches("does not use").count(), 1, "{text}");
    assert!(text.contains("--batch does not use --headers"), "{text}");
    assert!(!text.contains("--add-header"), "{text}");
}

/// `--links` with `--format json` on a plain fetch: exit code and stdout as
/// today (the page JSON), and one line on stderr saying the JSON carries no
/// link list.
#[test]
fn links_with_json_output_is_named_once_and_changes_nothing_else() {
    let bench = Bench::routed(vec![Route::html(
        "/page",
        "<html><body><p>Hello there, this page has a link.</p><a href=\"http://93.184.216.34/x\">x</a></body></html>",
    )]);
    let run = |links: bool| {
        let mut command = nab();
        for name in PROXY_VARS {
            command.env_remove(name);
        }
        command
            .env("NAB_NO_TELEMETRY", "1")
            .args([
                "fetch",
                "--cookies",
                "none",
                "--no-save",
                "--format",
                "json",
                "--proxy",
            ])
            .arg(bench.url());
        if links {
            command.arg("--links");
        }
        command
            .arg(format!("{ORIGIN_URL}/page"))
            .timeout(Duration::from_secs(60))
            .output()
            .expect("nab runs")
    };
    let without = run(false);
    let with = run(true);
    assert!(without.status.success(), "{without:?}");
    assert!(with.status.success(), "{with:?}");
    let baseline = String::from_utf8_lossy(&without.stdout).into_owned();
    let document: serde_json::Value = serde_json::from_str(baseline.trim())
        .unwrap_or_else(|error| panic!("baseline is not JSON ({error}): {baseline}"));
    assert!(
        document["markdown"]
            .as_str()
            .is_some_and(|text| text.contains("Hello there")),
        "{baseline}"
    );
    // The two runs time themselves, so the documents are compared on address
    // and status, not byte for byte. The body field is not compared: `--links`
    // keeps the page unconverted in it (existing behaviour, not this change).
    let with_document: serde_json::Value =
        serde_json::from_slice(&with.stdout).expect("--links run prints JSON");
    for key in ["url", "status"] {
        assert_eq!(with_document[key], document[key], "{key} differs");
    }
    let text = String::from_utf8_lossy(&with.stderr).into_owned();
    assert_eq!(
        text.matches("--links: the JSON output carries no link list")
            .count(),
        1,
        "{text}"
    );
    assert!(
        !String::from_utf8_lossy(&without.stderr).contains("carries no link list"),
        "no note without --links"
    );
}
