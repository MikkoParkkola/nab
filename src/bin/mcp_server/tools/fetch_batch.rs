//! `fetch_batch` tool — parallel multi-URL fetch with task-augmented support.

use std::fmt::Write as FmtWrite;
use std::time::{Duration, Instant};

use nab::robots::{Checked, Reason, RobotsCache, fetch_checked, no_pace};
use nab::{AcceleratedClient, SafeFetchConfig, SafeRequestOptions};
use rust_mcp_sdk::macros::{JsonSchema, mcp_tool};
use rust_mcp_sdk::schema::{CallToolResult, TextContent, schema_utils::CallToolError};
use serde::{Deserialize, Serialize};

use crate::structured::{BATCH_PREVIEW_LIMIT, build_structured, truncate_markdown};

/// The most redirects one URL follows (reqwest's default).
const MAX_REDIRECTS: u32 = 10;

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
                    let fetch_start = Instant::now();
                    let result =
                        fetch_checked(client, robots, "nab", &url, options, &no_pace).await;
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
                Ok(Checked::Fetched(response)) => {
                    let status = response.status.as_u16();
                    let body = response.text_lossy();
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
                Err(e) => {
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
