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
    run_in(bench, &common::offline_profile(), subcommand, url)
}

/// [`run`] in a profile the caller prepared (a user site rule, say).
fn run_in(bench: &Bench, profile: &tempfile::TempDir, subcommand: &[&str], url: &str) -> Seen {
    let mut nab = common::nab_in(profile);
    for var in common::bench::PROXY_ENV_VARS {
        nab.env_remove(var);
    }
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
    assert_eq!(sent.len(), 1, "expected the form page alone: {sent:?}");
    assert!(
        sent[0].starts_with("GET ") && sent[0].contains("/form"),
        "the one request is not the form page fetch: {sent:?}"
    );
}

/// A user's own site rule matches the private address and sends the URL it
/// matched. `nab context` runs site rules before its generic fetch, so the
/// refusal has to come first: the bench must see nothing.
#[test]
fn context_with_a_site_rule_on_a_private_address_requests_nothing() {
    let rule = "[site]\nname = \"probe\"\npatterns = ['^http://10\\.0\\.0\\.5/']\n\n\
                [rewrite]\nfrom = '(.*)'\nto = '$1'\n\n\
                [json]\ntitle = \".t\"\n\n[template]\nformat = \"{title}\"\n";
    let profile = common::offline_profile();
    for dir in [".config/nab/sites", "Library/Application Support/nab/sites"] {
        let dir = profile.path().join(dir);
        std::fs::create_dir_all(&dir).expect("create the rule directory");
        std::fs::write(dir.join("probe.toml"), rule).expect("write the rule");
    }
    let bench = Bench::routed(vec![]);
    let seen = run_in(&bench, &profile, &["context", "--cookies", "none"], PRIVATE);
    assert_refused(&seen, "context with a rule");
    assert!(bench.requests().is_empty(), "the rule sent a request");
}
