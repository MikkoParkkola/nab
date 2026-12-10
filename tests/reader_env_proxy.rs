// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! A rule with `request.client = "standard"` honours a proxy set only in the
//! environment (`HTTP_PROXY`), on its main request and its fallback, the
//! same as nab's default client.
//!
//! The probe runs in a child process (this test binary, re-run with a marker
//! variable) whose environment holds only the proxy setting under test: the
//! test changes no environment in a threaded process, and no `NO_PROXY` or
//! other proxy variable from the caller's environment can interfere.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex};

use nab::AcceleratedClient;
use nab::site::SiteProvider;
use nab::site::rules::config::SiteRuleConfig;
use nab::site::rules::provider::ApiRuleProvider;

const TEST_NAME: &str = "standard_client_rule_honours_the_environment_proxy";

/// Set in the child process only.
const CHILD_MARKER: &str = "NAB_ENV_PROXY_CHILD";

const PROXY_VARS: &[&str] = &[
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

const RULE: &str = r#"
[site]
name = "env-proxy-fixture"
patterns = ["^http://reader\\.invalid/"]

[rewrite]
from = "^http://reader\\.invalid/.*"
to = "http://reader.invalid/api"

[request]
client = "standard"
accept = "application/json"

[json]
title = ".title"

[template]
format = "{title}"

[[fallback]]
rewrite_from = "^http://reader\\.invalid/.*"
rewrite_to = "http://reader.invalid/page"
type = "html"

[fallback.css]
title = "h1"
"#;

/// Answer every request on `listener` with 403 and record its target.
fn serve_refusing_proxy(listener: &TcpListener, seen: &Mutex<Vec<String>>) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { return };
        let mut head = Vec::new();
        let mut buf = [0u8; 1024];
        while head.len() < 16 * 1024 && !head.windows(4).any(|w| w == b"\r\n\r\n") {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => head.extend_from_slice(&buf[..n]),
            }
        }
        let request = String::from_utf8_lossy(&head);
        let target = request.split(' ').nth(1).unwrap_or_default().to_string();
        seen.lock().unwrap().push(target);
        let _ = stream
            .write_all(b"HTTP/1.1 403 Refused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    }
}

/// Child side: read through the rule with a default client; the proxy from
/// the environment refuses every page.
fn child_probe() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let provider = ApiRuleProvider::new(SiteRuleConfig::from_toml(RULE).unwrap()).unwrap();
    let client = AcceleratedClient::new().unwrap();
    let err = runtime
        .block_on(provider.extract("http://reader.invalid/thread", &client, None, None))
        .expect_err("the proxy refuses every page");
    assert!(err.to_string().contains("HTTP 403"), "{err}");
}

#[test]
fn standard_client_rule_honours_the_environment_proxy() {
    if std::env::var_os(CHILD_MARKER).is_some() {
        child_probe();
        return;
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || serve_refusing_proxy(&listener, &log));

    let mut child = Command::new(std::env::current_exe().unwrap());
    child.args(["--exact", TEST_NAME, "--nocapture", "--test-threads=1"]);
    for var in PROXY_VARS {
        child.env_remove(var);
    }
    child
        .env("HTTP_PROXY", format!("http://127.0.0.1:{port}"))
        .env(CHILD_MARKER, "1");
    let status = child.status().expect("run the child probe");
    assert!(status.success(), "the child probe failed: {status}");
    assert_eq!(
        *seen.lock().unwrap(),
        ["http://reader.invalid/api", "http://reader.invalid/page"]
    );
}
