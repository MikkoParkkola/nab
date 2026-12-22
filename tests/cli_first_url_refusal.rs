// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! MIK-11415.PROXY.21: three commands stop at a bad first address.
//!
//! `nab context`, `nab spa` and `nab submit` used to run a blocking check on
//! the first address before sending; the send itself now makes that refusal.
//! These tests pin what a user sees: a refusal and no request at all. The
//! source scan in `no_blocking_first_url_check.rs` pins that the blocking call
//! is gone. The bench proxy records every request it is asked to make.

mod common;

use common::bench::{Bench, ORIGIN_URL, http_bytes_response};

/// An address in a private range.
const PRIVATE: &str = "http://10.0.0.5/";

/// What one run printed and how it ended.
struct Seen {
    succeeded: bool,
    said: String,
}

/// One nab run against `url`, with the bench as its only route out.
fn run(bench: &Bench, subcommand: &[&str], url: &str) -> Seen {
    let mut nab = common::nab();
    common::bench::PROXY_ENV_VARS.iter().for_each(|var| {
        nab.env_remove(var);
    });
    let done = nab
        .env("HTTP_PROXY", bench.url())
        .args(subcommand)
        .arg(url)
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .expect("nab runs");
    let mut said = String::from_utf8_lossy(&done.stdout).into_owned();
    said.push_str(&String::from_utf8_lossy(&done.stderr));
    Seen {
        succeeded: done.status.success(),
        said,
    }
}

fn assert_refused(seen: &Seen, what: &str) {
    assert!(
        seen.said.contains("denied range"),
        "{what}: no refusal was shown: {}",
        seen.said
    );
}

#[test]
fn context_refuses_a_private_address_and_requests_nothing() {
    let bench = Bench::routed(vec![]);
    let seen = run(&bench, &["context", "--cookies", "none"], PRIVATE);
    assert_refused(&seen, "context");
    assert!(bench.requests().is_empty(), "a request was sent");
}

#[test]
fn spa_refuses_a_private_address_and_requests_nothing() {
    let bench = Bench::routed(vec![]);
    let seen = run(&bench, &["spa", "--cookies", "none"], PRIVATE);
    assert!(!seen.succeeded, "spa went ahead: {}", seen.said);
    assert_refused(&seen, "spa");
    assert!(bench.requests().is_empty(), "a request was sent");
}

#[test]
fn submit_refuses_a_private_address_and_requests_nothing() {
    let bench = Bench::routed(vec![]);
    let seen = run(&bench, &["submit", "--cookies", "none"], PRIVATE);
    assert!(!seen.succeeded, "submit went ahead: {}", seen.said);
    assert_refused(&seen, "submit");
    assert!(bench.requests().is_empty(), "a request was sent");
}

/// The form page is public but its action names a private address: the page is
/// fetched, the action is refused, and nothing is sent to it.
#[test]
fn submit_refuses_a_form_action_naming_a_private_address() {
    let page = format!(
        "<html><body><form method=\"post\" action=\"{PRIVATE}post\">\
         <input name=\"a\" value=\"1\"></form></body></html>"
    );
    let bench = Bench::with_handler(std::sync::Arc::new(move |_request: &str| {
        http_bytes_response("200 OK", Some("text/html"), page.as_bytes())
    }));
    let seen = run(
        &bench,
        &["submit", "--cookies", "none"],
        &format!("{ORIGIN_URL}/form"),
    );
    assert!(!seen.succeeded, "submit went ahead: {}", seen.said);
    assert_refused(&seen, "submit action");
    let sent = bench.requests();
    assert!(!sent.is_empty(), "the form page was not fetched");
    assert!(
        sent.iter().all(|line| !line.contains("10.0.0.5")),
        "a request named the private address: {sent:?}"
    );
}
