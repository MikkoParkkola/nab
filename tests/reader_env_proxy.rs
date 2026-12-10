// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! A rule with `request.client = "standard"` honours a proxy set only in the
//! environment (`HTTP_PROXY`), on its main request and its fallback, the
//! same as nab's default client.
//!
//! This file holds one test on purpose: it sets a process environment
//! variable, which is sound only before any other thread exists.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use nab::AcceleratedClient;
use nab::site::SiteProvider;
use nab::site::rules::config::SiteRuleConfig;
use nab::site::rules::provider::ApiRuleProvider;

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
fn serve_refusing_proxy(listener: TcpListener, seen: Arc<Mutex<Vec<String>>>) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { return };
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).unwrap_or(0);
        let request = String::from_utf8_lossy(&buf[..n]);
        let target = request.split(' ').nth(1).unwrap_or_default().to_string();
        seen.lock().unwrap().push(target);
        let _ = stream
            .write_all(b"HTTP/1.1 403 Refused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    }
}

#[test]
fn standard_client_rule_honours_the_environment_proxy() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // SAFETY: this is the only test in this binary, and the variable is set
    // before this test starts any thread; nothing else in the process reads
    // or writes the environment concurrently.
    unsafe { std::env::set_var("HTTP_PROXY", format!("http://127.0.0.1:{port}")) };

    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || serve_refusing_proxy(listener, log));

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
    assert_eq!(
        *seen.lock().unwrap(),
        ["http://reader.invalid/api", "http://reader.invalid/page"]
    );
}
