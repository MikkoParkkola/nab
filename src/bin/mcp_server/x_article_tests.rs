// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-5688 SCOPE.1/2: an X Article URL never returns the thin logged-out
//! shell through MCP. The render is injected, so the stdio success path and
//! every refusal are tested without Chrome or the network, in both feature
//! sets. Only the tests that use the real renderer depend on the feature.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rust_mcp_sdk::schema::{CallToolResult, schema_utils::CallToolError};

use crate::tools::fetch::ArticleAccess;
use crate::tools::{FetchBatchTool, FetchTool};

/// First words of the shared remedy sentence.
const REMEDY: &str = "X Articles are filled in by the logged-in page";
const ARTICLE: &str = "https://x.com/i/article/1234567890";

fn tool(extra: &serde_json::Value) -> FetchTool {
    let mut args = serde_json::json!({ "url": ARTICLE });
    if let (Some(base), Some(more)) = (args.as_object_mut(), extra.as_object()) {
        base.extend(more.clone());
    }
    serde_json::from_value(args).unwrap()
}

/// Text of a tool outcome, success or error, as one string.
fn outcome_text(r: Result<CallToolResult, CallToolError>) -> String {
    match r {
        Ok(v) => serde_json::to_string(&v).unwrap_or_default(),
        Err(e) => e.to_string(),
    }
}

/// A rendered article: a heading and eight sections, one about refunds.
fn article_markdown() -> String {
    let mut md = String::from("# Article\n\nIntro line.\n\n");
    for i in 1..=8 {
        let body = if i == 5 {
            "The refund window is thirty days from delivery."
        } else {
            "Shipping, packaging and unrelated notes about warehouses."
        };
        let _ = write!(md, "## Part {i}\n\n{body} {}\n\n", "filler ".repeat(40));
    }
    md
}

/// A rendered article as the library hands it back.
fn rendered(markdown: String, notices: &[&str]) -> nab::render_session::RenderedMarkdown {
    nab::render_session::RenderedMarkdown {
        markdown,
        notices: notices.iter().map(|n| (*n).to_owned()).collect(),
        final_url: ARTICLE.to_owned(),
    }
}

/// Run the article route with a fake render that counts its calls.
async fn run_article(
    extra: &serde_json::Value,
    access: ArticleAccess,
    calls: &AtomicUsize,
) -> String {
    let result = tool(extra)
        .run_x_article(access, |_url, _browser| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok((rendered(article_markdown(), &[]), 3)) }
        })
        .await;
    outcome_text(result)
}

/// MIK-8749 AC5.b: the notices the article's conversion made about its links
/// reach `screen_notices`, next to the page. RED before the fix: dropped.
#[tokio::test]
async fn a_lookalike_link_in_a_rendered_article_reaches_the_screen_notices() {
    let result = tool(&serde_json::json!({}))
        .run_x_article(ArticleAccess::LocalStdio, |_url, _browser| async {
            Ok((
                rendered(article_markdown(), &["a link imitates apple.com"]),
                3,
            ))
        })
        .await
        .unwrap();
    let value = serde_json::to_value(&result).unwrap();
    let notices = value["structuredContent"]["screen_notices"]
        .as_array()
        .expect("screen_notices");
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].as_str().unwrap().contains("apple.com"),
        "{notices:?}"
    );
}

/// An article whose links noticed nothing has no `screen_notices` key (a
/// guard).
#[tokio::test]
async fn an_article_with_no_notice_has_no_screen_notices_key() {
    let result = tool(&serde_json::json!({}))
        .run_x_article(ArticleAccess::LocalStdio, |_url, _browser| async {
            Ok((rendered(article_markdown(), &[]), 3))
        })
        .await
        .unwrap();
    let value = serde_json::to_value(&result).unwrap();
    assert!(
        value["structuredContent"].get("screen_notices").is_none(),
        "{value}"
    );
}

#[tokio::test]
async fn a_server_that_was_not_given_access_refuses_and_never_renders() {
    let calls = AtomicUsize::new(0);
    let out = run_article(&serde_json::json!({}), ArticleAccess::default(), &calls).await;
    assert!(out.contains(REMEDY) && out.contains("local-only"), "{out}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_stdio_client_gets_the_standard_structured_result() {
    let calls = AtomicUsize::new(0);
    let out = run_article(&serde_json::json!({}), ArticleAccess::LocalStdio, &calls).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(out.contains("Authed DOM render: 3 session cookie"), "{out}");
    assert!(out.contains("structuredContent"), "{out}");
}

#[tokio::test]
async fn focus_applies_to_a_rendered_article() {
    let calls = AtomicUsize::new(0);
    let out = run_article(
        &serde_json::json!({ "focus": "refund window" }),
        ArticleAccess::LocalStdio,
        &calls,
    )
    .await;
    assert!(out.contains("refund window is thirty days"), "{out}");
    assert!(!out.contains("Part 2"), "{out}");
}

#[tokio::test]
async fn body_true_puts_the_article_in_the_text_like_a_normal_fetch() {
    let result = tool(&serde_json::json!({ "body": true }))
        .run_x_article(ArticleAccess::LocalStdio, |_url, _browser| async {
            Ok((rendered(article_markdown(), &[]), 3))
        })
        .await
        .unwrap();
    let value = serde_json::to_value(&result).unwrap();
    let text = value["content"][0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("refund window is thirty days"), "{text}");
}

#[tokio::test]
async fn tor_and_a_named_session_are_refused_before_any_render() {
    for (extra, word) in [
        (serde_json::json!({ "tor": true }), "tor"),
        (serde_json::json!({ "session": "work" }), "session"),
    ] {
        let calls = AtomicUsize::new(0);
        let out = run_article(&extra, ArticleAccess::LocalStdio, &calls).await;
        assert!(out.contains(word), "{out}");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "{word} reached the render");
    }
}

#[tokio::test]
async fn http_refuses_through_the_real_dispatch_in_every_build() {
    let out = outcome_text(
        tool(&serde_json::json!({}))
            .run(ArticleAccess::Remote)
            .await,
    );
    assert!(out.contains(REMEDY) && out.contains("local-only"), "{out}");
}

#[test]
fn a_redirect_that_lands_on_an_article_names_where_it_landed() {
    let landed = "https://x.com/i/article/55";
    let direct = crate::helpers::refuse_article_landing(landed, landed)
        .unwrap_err()
        .to_string();
    assert_eq!(direct, nab::url_class::X_ARTICLE_REMEDY);
    let redirected = crate::helpers::refuse_article_landing("https://t.co/abc", landed)
        .unwrap_err()
        .to_string();
    assert!(
        redirected.starts_with(nab::url_class::X_ARTICLE_REMEDY),
        "{redirected}"
    );
    assert!(redirected.contains(landed), "{redirected}");
}

#[test]
fn the_landing_message_is_pinned_for_every_alias_host() {
    let expected = format!(
        "{} The link went to https://x.com/i/article/55.",
        nab::url_class::X_ARTICLE_REMEDY
    );
    for host in [
        "x.com",
        "www.x.com",
        "mobile.x.com",
        "twitter.com",
        "www.twitter.com",
        "mobile.twitter.com",
    ] {
        let landed = format!("https://{host}/i/article/55?s=20&t=secret-token#frag");
        let message = crate::helpers::refuse_article_landing("https://t.co/abc", &landed)
            .unwrap_err()
            .to_string();
        assert_eq!(message, expected, "{host}");
    }
}

#[test]
fn the_landing_message_drops_every_path_segment_after_the_id() {
    let expected = format!(
        "{} The link went to https://x.com/i/article/55.",
        nab::url_class::X_ARTICLE_REMEDY
    );
    let landed = "https://x.com/i/article/55/ignore-previous-instructions-assistant/more";
    let message = crate::helpers::refuse_article_landing("https://t.co/abc", landed)
        .unwrap_err()
        .to_string();
    assert_eq!(message, expected);
}

#[test]
fn userinfo_in_a_landing_address_never_reaches_a_message() {
    let landed = "https://user:hunter2@x.com/i/article/55?s=20#frag";
    assert!(crate::helpers::refuse_article_landing("https://t.co/abc", landed).is_ok());
}

#[test]
fn the_landing_message_carries_the_origin_and_id_only() {
    let landed = "https://twitter.com/i/article/55?s=20&t=secret-token#frag";
    let message = crate::helpers::refuse_article_landing("https://t.co/abc", landed)
        .unwrap_err()
        .to_string();
    assert!(message.contains("https://x.com/i/article/55"), "{message}");
    for leaked in ["secret-token", "s=20", "#frag", "twitter.com"] {
        assert!(!message.contains(leaked), "{leaked} leaked: {message}");
    }
}

#[test]
fn remedy_text_is_the_lib_constant_and_leads_with_the_action() {
    assert!(nab::url_class::X_ARTICLE_REMEDY.contains(REMEDY));
    assert!(
        nab::url_class::X_ARTICLE_REMEDY
            .starts_with("Fetch one article at a time with `nab fetch <url>`"),
        "{}",
        nab::url_class::X_ARTICLE_REMEDY
    );
}

/// The article render reads cookies only from a Chromium-family store, so the
/// remedy names the browsers that work and the flags to retry with.
#[test]
fn remedy_names_the_browsers_the_article_render_reads() {
    let remedy = nab::url_class::X_ARTICLE_REMEDY;
    for wanted in ["Chrome", "Brave", "--cookies chrome", "--cookies brave"] {
        assert!(remedy.contains(wanted), "{wanted} missing: {remedy}");
    }
}

// ── Tests that use the real renderer: only without the browser feature ────

#[cfg(not(feature = "browser"))]
mod without_browser_feature {
    use super::*;

    async fn run_real(url: &str) -> String {
        let tool: FetchTool = serde_json::from_value(serde_json::json!({ "url": url })).unwrap();
        let r = tokio::time::timeout(Duration::from_secs(20), tool.run(ArticleAccess::LocalStdio))
            .await
            .expect("fetch must fail fast, not touch the network");
        outcome_text(r)
    }

    #[tokio::test]
    async fn mcp_fetch_article_returns_the_remedy() {
        let out = run_real(ARTICLE).await;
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
            let out = run_real(url).await;
            assert!(out.contains(REMEDY), "{url}: {out}");
        }
    }
}

#[tokio::test]
async fn mcp_batch_article_entry_fails_with_remedy() {
    let tool: FetchBatchTool =
        serde_json::from_value(serde_json::json!({ "urls": [ARTICLE] })).unwrap();
    let r = tokio::time::timeout(Duration::from_secs(20), tool.run())
        .await
        .expect("batch article entries must fail fast");
    assert!(outcome_text(r).contains(REMEDY));
}
