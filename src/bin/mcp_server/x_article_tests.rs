//! MIK-5688 SCOPE.1/2: an X Article URL never returns the thin logged-out
//! shell through MCP. Without the `browser` feature every entry point fails
//! fast with the named remedy; no network is touched.

#![cfg(not(feature = "browser"))]

use std::time::Duration;

use crate::tools::{FetchBatchTool, FetchTool};

/// First words of the shared remedy sentence.
const REMEDY: &str = "X Articles are filled in by the logged-in page";

/// Text of a tool outcome, success or error, as one string.
fn outcome_text<T: serde::Serialize, E: std::fmt::Display>(r: Result<T, E>) -> String {
    match r {
        Ok(v) => serde_json::to_string(&v).unwrap_or_default(),
        Err(e) => e.to_string(),
    }
}

async fn run_fetch(url: &str) -> String {
    let tool: FetchTool = serde_json::from_value(serde_json::json!({ "url": url })).unwrap();
    let r = tokio::time::timeout(Duration::from_secs(20), tool.run())
        .await
        .expect("fetch must fail fast, not touch the network");
    outcome_text(r)
}

async fn run_batch(urls: &[&str]) -> String {
    let tool: FetchBatchTool = serde_json::from_value(serde_json::json!({ "urls": urls })).unwrap();
    let r = tokio::time::timeout(Duration::from_secs(20), tool.run())
        .await
        .expect("batch article entries must fail fast");
    outcome_text(r)
}

#[tokio::test]
async fn mcp_fetch_article_without_browser_feature_returns_remedy() {
    let out = run_fetch("https://x.com/i/article/1234567890").await;
    assert!(out.contains(REMEDY), "got: {out}");
}

#[tokio::test]
async fn mcp_fetch_article_alias_hosts_return_remedy() {
    for url in [
        "https://twitter.com/i/article/1",
        "https://www.x.com/i/article/2",
        "https://mobile.twitter.com/i/article/3",
        "https://x.com/i/article/4/",
    ] {
        let out = run_fetch(url).await;
        assert!(out.contains(REMEDY), "{url}: {out}");
    }
}

#[tokio::test]
async fn mcp_batch_article_entry_fails_with_remedy() {
    let out = run_batch(&["https://x.com/i/article/1234567890"]).await;
    assert!(out.contains(REMEDY), "got: {out}");
}

#[tokio::test]
async fn http_transport_refuses_with_remedy_and_local_only_sentence() {
    // The flag is process-wide; every other test here expects the remedy too,
    // and the refusal text carries it, so they stay green in any order.
    crate::tools::fetch::HTTP_TRANSPORT.store(true, std::sync::atomic::Ordering::Relaxed);
    let out = run_fetch("https://x.com/i/article/55").await;
    assert!(
        out.contains(REMEDY) && out.contains("local-only"),
        "got: {out}"
    );
}

#[test]
fn remedy_text_is_the_lib_constant() {
    assert!(nab::url_class::X_ARTICLE_REMEDY.starts_with(REMEDY));
}
