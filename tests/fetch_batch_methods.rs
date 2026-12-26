// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11463 part D (row A1.10): `nab fetch --batch` sends one of its six
//! methods (read in ASCII without regard to case, sent in capitals) or refuses
//! the method. A method outside the list used to go out as a GET without a
//! word. The refusal happens before any request and names the method.

mod common;

use std::fs;
use std::time::Duration;

use common::bench::{Bench, ORIGIN_URL, PROXY_ENV_VARS, Route};
use common::nab;

/// A one-line list file holding the origin address; it lives as long as the
/// returned handle.
fn write_list() -> tempfile::NamedTempFile {
    let file = tempfile::NamedTempFile::new().expect("a temporary file");
    fs::write(file.path(), format!("{ORIGIN_URL}/page\n")).expect("fill the list");
    file
}

/// One-entry batch with `--method <method>`; the bench plays the proxy that
/// carries the request to the public-looking origin address.
fn run_batch(bench: &Bench, method: &str) -> std::process::Output {
    let list = write_list();
    let mut command = nab();
    command.env("NAB_NO_TELEMETRY", "1");
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    command.arg("fetch").arg("--batch").arg(list.path());
    command
        .args(["--method", method, "--proxy"])
        .arg(bench.url());
    command.args(["--no-save", "--cookies", "none"]);
    command
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs")
}

fn page_bench() -> Bench {
    // The batch asks for robots.txt first; an open one lets the page request go.
    Bench::routed(vec![
        Route::ok("/robots.txt", "text/plain", "User-agent: *\nAllow: /\n"),
        Route::html("/page", "<p>ok</p>"),
    ])
}

#[test]
fn a_method_outside_the_batch_list_is_refused_before_any_request() {
    for method in ["OPTIONS", "TRACE", "CONNECT", "PURGE", "po\u{17f}t"] {
        let bench = page_bench();
        let output = run_batch(&bench, method);
        let text = String::from_utf8_lossy(&output.stderr).into_owned();
        let code = output.status.code();
        assert!(code.is_some(), "{method}: killed, not refused: {text}");
        assert_ne!(code, Some(0), "{method}: the run did not fail: {text}");
        let names_both = text
            .lines()
            .any(|line| line.contains("--batch") && line.contains(method));
        assert!(names_both, "{method}: no line names --batch and it: {text}");
        let sent = bench.requests();
        assert_eq!(sent.len(), 0, "{method}: a request went out: {sent:?}");
    }
}

/// A method typed with a line break must not start a new line of the refusal:
/// the refusal prints it escaped, so no stderr line can be forged from it.
#[test]
fn a_refused_method_is_printed_escaped() {
    let bench = page_bench();
    let method = "PURGE\nnote: forged by the method";
    let output = run_batch(&bench, method);
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_ne!(output.status.code(), Some(0), "{text}");
    assert!(
        text.lines().all(|line| !line.starts_with("note: forged")),
        "a line was forged from the method: {text}"
    );
    assert!(
        text.contains("PURGE"),
        "the refusal does not name it: {text}"
    );
    assert_eq!(bench.requests().len(), 0, "a request went out");
}

#[test]
fn the_methods_the_batch_sends_go_out_in_capitals() {
    for method in ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "post"] {
        let bench = page_bench();
        let _ = run_batch(&bench, method);
        let wanted = method.to_ascii_uppercase();
        let sent = bench.requests();
        let found = sent
            .iter()
            .any(|line| line.split(' ').next() == Some(wanted.as_str()) && line.contains("/page"));
        assert!(found, "{method}: no {wanted} request in {sent:?}");
    }
}
