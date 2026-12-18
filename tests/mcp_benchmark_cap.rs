//! MIK-11469: the MCP `benchmark` tool reads each answer under the 10 MiB size
//! cap, as `fetch` does, times the sample to the cap, and reports how many
//! samples were cut (`cut` in each result, and a sentence in the text). The
//! pages come from the hermetic bench proxy at a logical public origin.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use common::bench::{Bench, ORIGIN_HOST, PROXY_ENV_VARS, Route};

const CAP: usize = 10 * 1024 * 1024;

/// A fresh profile whose browser-version cache is current, so the first use
/// makes no request around the bench proxy (the same seeding as
/// tests/bench_hermetic.rs).
fn offline_profile() -> tempfile::TempDir {
    let profile = tempfile::tempdir().expect("profile directory");
    let versions = serde_json::to_string(&nab::fingerprint::autoupdate::BrowserVersions::default())
        .expect("serialize the default browser versions");
    for dir in [".config/nab", "Library/Application Support/nab"] {
        let dir = profile.path().join(dir);
        std::fs::create_dir_all(&dir).expect("create the config directory");
        std::fs::write(dir.join("versions.json"), &versions).expect("seed the version cache");
    }
    profile
}

/// Calls the `benchmark` tool on `/page` with one iteration; returns the text
/// of the answer and the first entry of its structured results.
fn benchmark(page: Vec<u8>) -> (String, serde_json::Value) {
    let bench = Bench::routed(vec![Route::ok("/page", "text/html", page)]);
    let home = offline_profile();
    let mut command = Command::new(env!("CARGO_BIN_EXE_nab-mcp"));
    common::use_profile(&mut command, home.path());
    for var in PROXY_ENV_VARS {
        command.env_remove(var);
    }
    let mut child = command
        .env("HTTP_PROXY", bench.url())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nab-mcp");
    let request = serde_json::json!({
        "jsonrpc": "2.0", "id": 11469, "method": "tools/call",
        "params": {
            "name": "benchmark",
            "arguments": { "urls": format!("http://{ORIGIN_HOST}/page"), "iterations": 1 },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    });
    let mut stdin = child.stdin.take().expect("stdin");
    writeln!(stdin, "{request}").expect("send the request");
    let stdout = child.stdout.take().expect("stdout");
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if message.get("id") == Some(&serde_json::json!(11469)) {
                let _ = sender.send(message);
                return;
            }
        }
    });
    let response = receiver.recv_timeout(Duration::from_secs(60));
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let message = response.expect("an MCP response");
    assert!(message.get("error").is_none(), "MCP error: {message}");
    let result = &message["result"];
    let text = result["content"]
        .as_array()
        .expect("content items")
        .iter()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let first = result["structuredContent"]["results"][0].clone();
    (text, first)
}

/// A page over the cap still times, and the result says its one sample was cut.
#[test]
fn a_page_over_the_cap_is_timed_to_the_cap_and_reported_cut() {
    let (text, entry) = benchmark(vec![b' '; CAP + 1]);
    assert_eq!(entry["iterations"], 1, "{entry}");
    assert_eq!(entry["errors"], 0, "{entry}");
    assert_eq!(entry["cut"], 1, "{entry}");
    assert!(
        text.contains(&format!("Cut at the {CAP}-byte cap: 1 of 1 iterations")),
        "the cut sample is not named: {text}"
    );
}

/// A page under the cap has `cut` 0 and no sentence (the control).
#[test]
fn a_page_under_the_cap_is_not_reported_cut() {
    let (text, entry) = benchmark(b"<html><body>small</body></html>".to_vec());
    assert_eq!(entry["iterations"], 1, "{entry}");
    assert_eq!(entry["cut"], 0, "{entry}");
    assert!(!text.contains("Cut at"), "a cut was reported: {text}");
}
