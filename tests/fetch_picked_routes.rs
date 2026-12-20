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

    fn url(&self) -> String {
        let port = self.listener.local_addr().expect("address").port();
        format!("ws://127.0.0.1:{port}/devtools/browser/none")
    }

    fn connected(&self) -> bool {
        // A connection waits in the backlog until accepted.
        self.listener.accept().is_ok()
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

/// A `nab` command with no proxy variable, no telemetry heartbeat, and the
/// loopback bench admitted as a target, so a request to it is observable.
fn clean_command(cdp: &str) -> common::Nab {
    let mut command = nab();
    for name in PROXY_VARS {
        command.env_remove(name);
    }
    command
        .env("NAB_BROWSER_CDP_WS", cdp)
        .env("NAB_NO_TELEMETRY", "1")
        .env("NAB_SSRF_ALLOW_PRIVATE", "1")
        .timeout(Duration::from_secs(60));
    command
}

/// Runs `nab fetch <route flags> <extra> <bench target>` and returns stderr,
/// checking that the run failed and that neither the target nor the browser
/// endpoint was contacted.
fn refused(route: &[&str], extra: &[&str]) -> String {
    let cdp = FakeCdp::start();
    let bench = Bench::routed(vec![Route::html("/page", "<html><body>x</body></html>")]);
    let output = clean_command(&cdp.url())
        .arg("fetch")
        .args(route)
        .args(extra)
        .arg(format!("{}/page", bench.url()))
        .output()
        .expect("nab runs");
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!output.status.success(), "{route:?} {extra:?}: {text}");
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

/// A refusal names the option and the route, and says it came first.
fn assert_refusal_names(text: &str, option: &str, route: &str) {
    assert!(text.contains(option), "names {option}: {text}");
    assert!(text.contains(route), "names {route}: {text}");
    assert!(text.contains("before any request"), "{text}");
}

#[test]
fn render_refuses_each_request_shape_and_cookie_option_before_any_request() {
    for extra in [
        &["--method", "POST"][..],
        &["--data", "a=b"],
        &["--add-header", "X-Test: 1"],
        &["--cookies", "none"],
    ] {
        let text = refused(&["--render"], extra);
        assert_refusal_names(&text, extra[0], "--render");
    }
}

#[test]
fn render_dom_refuses_each_request_shape_option_and_no_cookies_before_any_request() {
    for extra in [
        &["--method", "POST"][..],
        &["--data", "a=b"],
        &["--add-header", "X-Test: 1"],
        &["--cookies", "none"],
    ] {
        let text = refused(&["--render-dom"], extra);
        assert_refusal_names(&text, extra[0], "--render-dom");
    }
}

/// `--cookies <browser>` adds that browser's cookies to the ones
/// `--render-dom` imports, so a named source is not refused there; only `none`
/// is, because the browser's own cookies are copied whatever the source says
/// (guard: passes before and after).
#[test]
fn render_dom_does_not_refuse_a_named_cookie_source() {
    let cdp = FakeCdp::start();
    let output = clean_command(&cdp.url())
        .args(["fetch", "--render-dom", "--cookies", "firefox"])
        .arg("http://93.184.216.34/page")
        .timeout(Duration::from_secs(8))
        .output()
        .expect("nab runs");
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!text.contains("before any request"), "{text}");
}

/// `--method GET` and `--cookies auto` spelled out are the defaults: they
/// decide nothing (guard: passes before and after).
#[test]
fn a_spelled_out_default_is_not_an_ignored_option() {
    let cdp = FakeCdp::start();
    let output = clean_command(&cdp.url())
        .args(["fetch", "--render", "--method", "GET", "--cookies", "auto"])
        .arg("http://93.184.216.34/page")
        .timeout(Duration::from_secs(8))
        .output()
        .expect("nab runs");
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!text.contains("before any request"), "{text}");
    assert!(!text.contains("does not use"), "{text}");
}

/// The ignored-option note: `--render --headers` still renders (the browser
/// is contacted), and says once, before the work, that `--headers` is not used.
#[test]
fn render_names_an_option_it_does_not_use_once_and_still_renders() {
    let cdp = FakeCdp::start();
    let output = clean_command(&cdp.url())
        .args(["fetch", "--render", "--headers"])
        .arg("http://93.184.216.34/page")
        .timeout(Duration::from_secs(8))
        .output()
        .expect("nab runs");
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(text.matches("does not use").count(), 1, "{text}");
    assert!(text.contains("--render does not use --headers"), "{text}");
}

#[test]
fn render_with_no_ignored_option_prints_no_note() {
    let cdp = FakeCdp::start();
    let output = clean_command(&cdp.url())
        .args(["fetch", "--render"])
        .arg("http://93.184.216.34/page")
        .timeout(Duration::from_secs(8))
        .output()
        .expect("nab runs");
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!text.contains("does not use"), "{text}");
}

/// A batch uses `--add-header` (no note) and does not use `--headers` (one
/// note for the whole run, not one per URL).
#[test]
fn batch_names_an_unused_option_once_per_run_and_never_a_used_one() {
    let bench = Bench::routed(vec![
        Route::html("/a", "<html><body>first page</body></html>"),
        Route::html("/b", "<html><body>second page</body></html>"),
    ]);
    let dir = tempfile::tempdir().expect("temp dir");
    let list = dir.path().join("urls.txt");
    fs::write(&list, format!("{0}/a\n{0}/b\n", bench.url())).expect("write batch file");
    let cdp = FakeCdp::start();
    let output = clean_command(&cdp.url())
        .args(["fetch", "--batch"])
        .arg(&list)
        .args(["--add-header", "X-Test: 1", "--headers"])
        .output()
        .expect("nab runs");
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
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
    assert_eq!(with.status.code(), without.status.code());
    assert_eq!(
        String::from_utf8_lossy(&with.stdout),
        String::from_utf8_lossy(&without.stdout)
    );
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
