//! MIK-11473: what a headerless XML document with a document type
//! (`<!DOCTYPE invoice>`) turns into, with and without a byte-order mark in
//! front, through `nab fetch` and through `nab submit`. The router's fallback
//! sniff takes any body that starts with "<!" for a page, so the unmarked
//! document is rendered as HTML. The question this file settles by running:
//! does a mark change that? The two outputs are compared, and both are printed in
//! the failure message, so the same file run on main and on the branch shows what
//! each does.

#![allow(deprecated)] // cargo_bin deprecation — replacement not yet stable

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::bench::{Bench, ORIGIN_URL, PROXY_ENV_VARS, Route, http_bytes_response};
use common::nab;

const XML: &str = "<!DOCTYPE invoice><invoice><total>4711</total><note>Paid in full, \
                   and the sentence runs on a while so the extractor finds plenty of text here</note></invoice>";

const FORM: &str = r#"<html><body><form method="get" action="/result"><input name="q" value="v"></form></body></html>"#;

fn marked(body: &str) -> Vec<u8> {
    let mut bytes = b"\xEF\xBB\xBF".to_vec();
    bytes.extend_from_slice(body.as_bytes());
    bytes
}

fn fetch_stdout(body: Vec<u8>) -> String {
    let bench = Bench::routed(vec![Route {
        path: "/page",
        status: "200 OK",
        content_type: None,
        body,
    }]);
    let output = nab()
        .args([
            "fetch",
            "--cookies",
            "none",
            "--no-save",
            "--format",
            "json",
            "--proxy",
        ])
        .arg(bench.url())
        .arg(format!("{ORIGIN_URL}/page"))
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let document: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_default();
    document["markdown"].as_str().unwrap_or(&stdout).to_owned()
}

fn submit_markdown(body: Vec<u8>) -> String {
    let bench = Bench::with_handler(Arc::new(move |request: &str| {
        let line = request.lines().next().unwrap_or_default();
        if line.contains("/form ") {
            return http_bytes_response("200 OK", Some("text/html"), FORM.as_bytes());
        }
        if line.contains("/result?q=v ") {
            return http_bytes_response("200 OK", None, &body);
        }
        http_bytes_response("404 Not Found", Some("text/plain"), b"wrong request")
    }));
    let mut command = nab();
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    let output = command
        .env("HTTP_PROXY", bench.url())
        .args(["submit", "--cookies", "none", "--format", "json"])
        .arg(format!("{ORIGIN_URL}/form"))
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let document: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_default();
    document["markdown"].as_str().unwrap_or(&stdout).to_owned()
}

/// A mark in front of the document does not change how it is shown.
#[test]
fn a_mark_does_not_change_how_a_headerless_xml_document_is_fetched() {
    let plain = fetch_stdout(XML.as_bytes().to_vec());
    let with_mark = fetch_stdout(marked(XML));
    assert_eq!(
        plain, with_mark,
        "fetch: without a mark:\n{plain}\nwith a mark:\n{with_mark}"
    );
}

#[test]
fn a_mark_does_not_change_how_a_headerless_xml_document_is_submitted() {
    let plain = submit_markdown(XML.as_bytes().to_vec());
    let with_mark = submit_markdown(marked(XML));
    assert_eq!(
        plain, with_mark,
        "submit: without a mark:\n{plain}\nwith a mark:\n{with_mark}"
    );
}
