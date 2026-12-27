// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11463 A1.9: what `nab fetch --data` sends. With no `-X`, a body means a
//! POST, as curl does; an explicit `-X` is always honoured, so `-X GET --data`
//! is still a GET with a body, by the user's own word.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::bench::{Bench, ORIGIN_URL, PROXY_ENV_VARS, http_bytes_response};
use common::nab;

/// Runs `nab fetch <args> <url>` against a bench that records every request,
/// and returns the method and the body of the first one the site saw.
fn first_request(args: &[&str]) -> (String, String) {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = Arc::clone(&seen);
    let bench = Bench::with_handler(Arc::new(move |request: &str| {
        log.lock().unwrap().push(request.to_owned());
        http_bytes_response(
            "200 OK",
            Some("text/html"),
            b"<html><body><p>A page with enough words to be read as a page.</p></body></html>",
        )
    }));
    let mut command = nab();
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    let output = command
        .env("NAB_NO_TELEMETRY", "1")
        .args(["fetch", "--cookies", "none", "--no-save", "--proxy"])
        .arg(bench.url())
        .args(args)
        .arg(format!("{ORIGIN_URL}/submit"))
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs");
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = seen.lock().unwrap().clone();
    let first = requests
        .first()
        .unwrap_or_else(|| panic!("{args:?}: no request seen"));
    let method = first
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_owned();
    let body = first
        .split_once("\r\n\r\n")
        .map_or("", |(_, body)| body)
        .to_owned();
    (method, body)
}

#[test]
fn data_alone_sends_a_post_with_the_body() {
    let (method, body) = first_request(&["--data", "a=b"]);
    assert_eq!(method, "POST");
    assert_eq!(body, "a=b");
}

#[test]
fn an_explicit_get_with_data_is_a_get_with_the_body() {
    let (method, body) = first_request(&["-X", "GET", "--data", "a=b"]);
    assert_eq!(method, "GET");
    assert_eq!(body, "a=b");
}

#[test]
fn an_explicit_put_with_data_is_a_put_with_the_body() {
    let (method, body) = first_request(&["-X", "PUT", "--data", "a=b"]);
    assert_eq!(method, "PUT");
    assert_eq!(body, "a=b");
}

/// Guard (passes before and after): no `--data`, no `-X`, a plain GET.
#[test]
fn no_data_is_a_get() {
    let (method, body) = first_request(&[]);
    assert_eq!(method, "GET");
    assert_eq!(body, "");
}
