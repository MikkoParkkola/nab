//! A rule with `request.client = "standard"` honours a proxy set only in the
//! environment (`HTTP_PROXY`), on its main request and its fallback, the
//! same as nab's default client.
//!
//! The probe runs in a child process (this test binary, re-run with a marker
//! variable) whose environment holds only the proxy setting under test: the
//! test changes no environment in a threaded process, and no `NO_PROXY` or
//! other proxy variable from the caller's environment can interfere.

mod common;

use std::process::Command;
use std::sync::Arc;

use common::bench::{Bench, http_bytes_response};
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

    // A refusing proxy: every request gets a 403 and is recorded by the bench.
    let bench = Bench::with_handler(Arc::new(|_| http_bytes_response("403 Refused", None, b"")));

    let mut child = Command::new(std::env::current_exe().unwrap());
    child.args(["--exact", TEST_NAME, "--nocapture", "--test-threads=1"]);
    for var in PROXY_VARS {
        child.env_remove(var);
    }
    child.env("HTTP_PROXY", bench.url()).env(CHILD_MARKER, "1");
    let status = child.status().expect("run the child probe");
    assert!(status.success(), "the child probe failed: {status}");
    bench.assert_clean();
    let targets: Vec<String> = bench
        .requests()
        .iter()
        .map(|line| line.split(' ').nth(1).unwrap_or_default().to_string())
        .collect();
    assert_eq!(
        targets,
        ["http://reader.invalid/api", "http://reader.invalid/page"]
    );
}
