//! `fetch_batch` tool — parallel multi-URL fetch with task-augmented support.

use std::fmt::Write as FmtWrite;
use std::time::{Duration, Instant};

use nab::robots::{Checked, RobotsCache, fetch_checked};
use nab::{AcceleratedClient, SafeFetchConfig, SafeRequestOptions};
use rust_mcp_sdk::macros::{JsonSchema, mcp_tool};
use rust_mcp_sdk::schema::{CallToolResult, TextContent, schema_utils::CallToolError};
use serde::{Deserialize, Serialize};

use crate::structured::{BATCH_PREVIEW_LIMIT, build_structured, truncate_markdown};

/// The most redirects one URL follows (reqwest's default).
const MAX_REDIRECTS: u32 = 10;

/// Paces every request of a batch (robots.txt lookups and redirect hops
/// included) per domain, against the whole process: the watch poller shares
/// this pacer, so a batch and a poll do not hit one origin together. No pacing
/// logic lives here (the pacer reads the host in lower case without a trailing
/// dot), so this copy of the watch poller's callback cannot drift from it.
fn paced(hop: &url::Url) -> futures::future::BoxFuture<'static, ()> {
    let domain = hop.host_str().unwrap_or_default().to_owned();
    Box::pin(async move { nab::rate_limit::shared_domain_pacer().wait(&domain).await })
}

// ─── Tool definition ─────────────────────────────────────────────────────────

#[mcp_tool(
    name = "fetch_batch",
    description = "Fetch multiple URLs concurrently.

Each URL's robots.txt is read first; a URL it disallows for nab is not requested and comes back with status null and a `skipped` field. Redirects are followed hop by hop, each under the SSRF policy.

Returns: Results for each URL with timing.",
    read_only_hint = true,
    open_world_hint = true
)]
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct FetchBatchTool {
    urls: Vec<String>,
}

impl FetchBatchTool {
    pub async fn run(&self) -> Result<CallToolResult, CallToolError> {
        let start = Instant::now();
        // Redirects are followed by `request_safe`, which vets every hop, with
        // robots.txt asked for each target first. One answer per origin per
        // call. The client is guarded like the shared one (MIK-11358).
        let policy = nab::SsrfPolicy::from_env();
        let client = AcceleratedClient::new_guarded(
            policy.clone(),
            nab::Redirects::NoFollow,
            &nab::Route::Environment,
        )
        .map_err(|e| CallToolError::from_message(e.to_string()))?;
        let client = &client;
        let day = Duration::from_hours(24);
        let robots = RobotsCache::new(day, day);

        let tasks: Vec<_> = self
            .urls
            .iter()
            .map(|url| {
                let url = url.clone();
                let robots = &robots;
                let options = SafeRequestOptions {
                    config: SafeFetchConfig {
                        max_redirects: MAX_REDIRECTS,
                        prefer_markdown: false,
                        ..SafeFetchConfig::default()
                    },
                    ssrf_policy: policy.clone(),
                    ..SafeRequestOptions::default()
                };
                async move {
                    // The item is built here, so the body of a finished URL is
                    // dropped while the slower ones are still running.
                    let fetch_start = Instant::now();
                    // A batch does not render, so an article, named or reached
                    // by a redirect, gets the shared remedy and no request at all
                    // when it is named.
                    let result = if nab::url_class::is_x_article_url(&url) {
                        Err(anyhow::anyhow!(nab::url_class::X_ARTICLE_REMEDY))
                    } else {
                        match fetch_checked(client, robots, "nab", &url, options, &paced, None)
                            .await
                        {
                            Ok(Checked::Fetched(page))
                                if nab::url_class::is_x_article_url(page.url.as_str()) =>
                            {
                                Err(anyhow::anyhow!(nab::url_class::X_ARTICLE_REMEDY))
                            }
                            other => other,
                        }
                    };
                    render(&url, result, fetch_start.elapsed())
                }
            })
            .collect();

        let results = futures::future::join_all(tasks).await;
        let total_elapsed = start.elapsed();
        let mut output = format!("🚀 Batch fetch: {} URLs\n\n", self.urls.len());
        let mut structured_items: Vec<serde_json::Value> = Vec::new();

        for (text, item) in results {
            output.push_str(&text);
            structured_items.push(item);
        }

        let _ = write!(
            output,
            "\n[Total: {:.2}s for {} URLs]",
            total_elapsed.as_secs_f64(),
            self.urls.len()
        );

        let structured =
            build_structured([("results", serde_json::Value::Array(structured_items))]);
        let mut result = CallToolResult::text_content(vec![TextContent::from(output)]);
        result.structured_content = Some(structured);
        Ok(result)
    }
}

/// The text block and the structured item of one URL's outcome. The response
/// body is dropped here, so only its preview is kept.
fn render(
    url: &str,
    result: anyhow::Result<Checked>,
    elapsed: Duration,
) -> (String, serde_json::Value) {
    let mut text = format!("=== {url} ===\n");
    let elapsed_ms = elapsed.as_secs_f64() * 1000.0;
    let item = match result {
        Ok(Checked::Fetched(response)) => {
            let status = response.status.as_u16();
            // Said in both formats, so a prefix is never taken for the page.
            let note = response.cap_note();
            let truncated = response.truncated;
            let body = response.text_lossy();
            let preview = truncate_markdown(&body, BATCH_PREVIEW_LIMIT);
            let _ = writeln!(
                text,
                "Status: {status} | {elapsed_ms:.0}ms | {} bytes\n{preview}\n",
                response.body.len()
            );
            if let Some(note) = &note {
                let _ = writeln!(text, "{note}\n");
            }
            let mut item = serde_json::json!({
                "url": url,
                "status": status,
                "content": preview,
                "timing_ms": elapsed_ms,
            });
            if truncated {
                item["truncated"] = true.into();
            }
            if let Some(note) = note {
                item["note"] = note.into();
            }
            item
        }
        Ok(Checked::Skipped {
            url: target,
            reason,
        }) => {
            let why = reason.describe();
            let note = if target == url {
                format!("skipped: {why}")
            } else {
                format!("skipped: {why} ({target})")
            };
            let _ = writeln!(text, "{note}\n");
            serde_json::json!({
                "url": url,
                "status": null,
                "skipped": reason.label(),
                "content": note,
                "timing_ms": elapsed_ms,
            })
        }
        Err(e) => {
            let msg = format!("{e:#}");
            let _ = writeln!(text, "Error: {msg}\n");
            serde_json::json!({
                "url": url,
                "status": null,
                "content": msg,
                "timing_ms": elapsed_ms,
            })
        }
    };
    (text, item)
}

#[cfg(test)]
mod tests {
    use super::*;

    // MIK-11450.UPB.7 (PR 569): a batch's requests are paced through the
    // process-wide pacer, so two requests to one domain are an interval apart
    // (200 ms in the library; the bound here is lower to leave room for the
    // clock). Fails when `paced` stops pacing (one-line revert: its body
    // becomes `Box::pin(async {})`).
    #[tokio::test]
    async fn a_batchs_requests_to_one_domain_are_paced() {
        let hop = url::Url::parse("https://batch-pacing.test/robots.txt").expect("a URL");
        paced(&hop).await;
        let started = Instant::now();
        paced(&hop).await;
        assert!(
            started.elapsed() >= Duration::from_millis(150),
            "the second request to one domain was not delayed: {:?}",
            started.elapsed()
        );
    }

    fn fetched(truncated: bool) -> anyhow::Result<Checked> {
        Ok(Checked::Fetched(nab::SafeFetchResponse {
            status: reqwest::StatusCode::OK,
            version: reqwest::Version::HTTP_11,
            url: "http://page.test/".parse().expect("url"),
            content_type: "text/html".to_owned(),
            headers: Vec::new(),
            body: bytes::Bytes::from_static(b"<p>kept</p>"),
            truncated,
            redirect_count: 0,
        }))
    }

    /// MIK-11453 CHS.1: the batch preview is decoded by the header's charset,
    /// and the byte count shown is the retained body, not the decoded text.
    #[test]
    fn a_batch_entry_reads_the_header_charset_and_counts_body_bytes() {
        let body: &[u8] = b"<p>caf\xE9 \x93x\x94</p>";
        let mut page = fetched(false);
        if let Ok(Checked::Fetched(response)) = &mut page {
            response.content_type = "text/html; charset=windows-1252".to_owned();
            response.body = bytes::Bytes::from_static(body);
        }
        let (text, item) = render("http://page.test/", page, Duration::ZERO);
        let content = item["content"].as_str().expect("a preview");
        assert!(content.contains("café \u{201c}x\u{201d}"), "{content}");
        assert!(!content.contains('\u{fffd}'), "{content}");
        assert!(text.contains(&format!("| {} bytes", body.len())), "{text}");
    }

    #[test]
    fn a_partial_206_entry_carries_the_note_but_is_not_flagged_cut() {
        let mut partial = fetched(false);
        if let Ok(Checked::Fetched(response)) = &mut partial {
            response.status = reqwest::StatusCode::PARTIAL_CONTENT;
        }
        let (text, item) = render("http://page.test/", partial, Duration::ZERO);
        assert_eq!(item["status"], 206, "{item}");
        assert!(item.get("truncated").is_none(), "{item}");
        let note = item["note"].as_str().expect("a note for a partial answer");
        assert!(text.contains(note), "{text}");
    }

    #[test]
    fn an_entry_cut_at_the_cap_says_so_in_both_formats() {
        let (text, item) = render("http://page.test/", fetched(true), Duration::ZERO);
        assert_eq!(item["truncated"], true, "{item}");
        let note = item["note"].as_str().expect("a note");
        assert!(note.contains("TRUNCATED"), "{note}");
        assert!(text.contains("TRUNCATED"), "{text}");

        let (text, item) = render("http://page.test/", fetched(false), Duration::ZERO);
        assert!(item.get("truncated").is_none() && item.get("note").is_none());
        assert!(!text.contains("TRUNCATED"), "{text}");
    }
}
