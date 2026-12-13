//! `fetch_batch` tool — parallel multi-URL fetch with task-augmented support.

use std::fmt::Write as FmtWrite;
use std::time::{Duration, Instant};

use nab::AcceleratedClient;
use nab::robots::{Hooks, Reason, RobotsCache, Sent, send_checked};
use rust_mcp_sdk::macros::{JsonSchema, mcp_tool};
use rust_mcp_sdk::schema::{CallToolResult, TextContent, schema_utils::CallToolError};
use serde::{Deserialize, Serialize};

use crate::structured::{BATCH_PREVIEW_LIMIT, build_structured, truncate_markdown};

/// The most redirects one URL follows (reqwest's default).
const MAX_REDIRECTS: usize = 10;

// ─── Tool definition ─────────────────────────────────────────────────────────

#[mcp_tool(
    name = "fetch_batch",
    description = "Fetch multiple URLs in parallel with HTTP/2 multiplexing.

Uses connection pooling and multiplexing for maximum efficiency.
All URLs are fetched concurrently.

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
        // The batch asks robots.txt, so redirects are followed here, one hop at
        // a time, with the check on each target. One answer per origin per call.
        // The client is guarded like the shared one (MIK-11358): the first URL
        // and every redirect target go through its check before a request.
        let client = AcceleratedClient::new_guarded(
            nab::SsrfPolicy::from_env(),
            nab::Redirects::NoFollow,
            &nab::Route::Environment,
        )
        .map_err(|e| CallToolError::from_message(e.to_string()))?;
        let client = &client;
        let http = client.inner();
        let day = Duration::from_hours(24);
        let robots = RobotsCache::new(day, day);

        let tasks: Vec<_> = self
            .urls
            .iter()
            .map(|url| {
                let url = url.clone();
                let robots = &robots;
                async move {
                    let fetch_start = Instant::now();
                    let result = match client.check_url(&url) {
                        Err(e) => Sent::Failed(e),
                        Ok(()) => {
                            send_checked(
                                robots,
                                "nab",
                                http,
                                &url,
                                MAX_REDIRECTS,
                                |target, _hop| http.get(target),
                                Hooks {
                                    pace: |_| async {},
                                    vet: |next: &str| client.check_url(next),
                                },
                            )
                            .await
                        }
                    };
                    (url, result, fetch_start.elapsed())
                }
            })
            .collect();

        let results = futures::future::join_all(tasks).await;
        let total_elapsed = start.elapsed();
        let mut output = format!("🚀 Batch fetch: {} URLs\n\n", self.urls.len());
        let mut structured_items: Vec<serde_json::Value> = Vec::new();

        for (url, result, elapsed) in results {
            let _ = writeln!(output, "=== {url} ===");
            let elapsed_ms = elapsed.as_secs_f64() * 1000.0;
            match result {
                Sent::Response(response) => {
                    let status = response.status().as_u16();
                    let body = response.text().await.unwrap_or_default(); // Body read errors → empty string (non-fatal)
                    let preview = truncate_markdown(&body, BATCH_PREVIEW_LIMIT);
                    let _ = writeln!(
                        output,
                        "Status: {status} | {elapsed_ms:.0}ms | {} bytes\n{preview}\n",
                        body.len()
                    );
                    structured_items.push(serde_json::json!({
                        "url": url,
                        "status": status,
                        "content": preview,
                        "timing_ms": elapsed_ms,
                    }));
                }
                Sent::Skipped {
                    url: target,
                    reason,
                } => {
                    let why = reason.describe();
                    let note = if target == url {
                        format!("skipped: {why}")
                    } else {
                        format!("skipped: {why} ({target})")
                    };
                    let _ = writeln!(output, "{note}\n");
                    let skipped = match reason {
                        Reason::Disallowed => "robots.txt",
                        Reason::Unreachable => "robots.txt unreachable",
                    };
                    structured_items.push(serde_json::json!({
                        "url": url,
                        "status": null,
                        "skipped": skipped,
                        "content": note,
                        "timing_ms": elapsed_ms,
                    }));
                }
                Sent::Failed(e) => {
                    let msg = format!("{e:#}");
                    let _ = writeln!(output, "Error: {msg}\n");
                    structured_items.push(serde_json::json!({
                        "url": url,
                        "status": null,
                        "content": msg,
                        "timing_ms": elapsed_ms,
                    }));
                }
            }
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
