//! `benchmark` tool — multi-iteration URL timing statistics.

use std::fmt::Write as FmtWrite;
use std::time::Instant;

use rust_mcp_sdk::macros::{JsonSchema, mcp_tool};
use rust_mcp_sdk::schema::{CallToolResult, TextContent, schema_utils::CallToolError};
use serde::{Deserialize, Serialize};

use crate::structured::build_structured;
use crate::tools::client::get_client;

// ─── Tool definition ─────────────────────────────────────────────────────────

#[mcp_tool(
    name = "benchmark",
    description = "Benchmark fetching URLs with timing statistics.

Measures min/avg/max response times over multiple iterations.

Returns: Benchmark results with timing statistics.",
    read_only_hint = true,
    open_world_hint = true
)]
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct BenchmarkTool {
    urls: String,
    #[serde(default = "default_iterations")]
    iterations: u32,
}

fn default_iterations() -> u32 {
    3
}

/// What the samples of one URL came to.
struct UrlResult {
    url: String,
    /// Milliseconds of each sample that got an answer.
    times: Vec<f64>,
    /// Samples that got none (refused, failed).
    errors: u32,
    /// Samples whose body was cut at the size cap.
    cut: u32,
    /// Samples asked for.
    #[allow(dead_code)] // read by the report of a URL no sample of which succeeded
    iterations: usize,
    /// The error text of the first failed sample.
    #[allow(dead_code)] // read by the report of a URL no sample of which succeeded
    first_error: Option<String>,
}

impl UrlResult {
    /// The lines this URL adds to the text answer; nothing when no sample
    /// succeeded.
    fn text(&self) -> String {
        let mut out = String::new();
        if self.times.is_empty() {
            return out;
        }
        let count = f64::from(u32::try_from(self.times.len()).unwrap_or(u32::MAX));
        let avg = self.times.iter().sum::<f64>() / count;
        let min = self.times.iter().copied().fold(f64::INFINITY, f64::min);
        let max = self.times.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let _ = writeln!(out, "📊 {}", self.url);
        let errors = if self.errors > 0 {
            format!(" | Errors: {}", self.errors)
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "   Avg: {avg:.2}ms | Min: {min:.2}ms | Max: {max:.2}ms{errors}"
        );
        if self.cut > 0 {
            let _ = writeln!(
                out,
                "   Cut at the {}-byte cap: {} of {} iterations",
                nab::DEFAULT_MAX_BODY_SIZE,
                self.cut,
                self.times.len()
            );
        }
        out.push('\n');
        out
    }

    /// The structured item for this URL; none when no sample succeeded.
    fn json(&self) -> Option<serde_json::Value> {
        if self.times.is_empty() {
            return None;
        }
        let count = f64::from(u32::try_from(self.times.len()).unwrap_or(u32::MAX));
        let avg = self.times.iter().sum::<f64>() / count;
        let min = self.times.iter().copied().fold(f64::INFINITY, f64::min);
        let max = self.times.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        Some(serde_json::json!({
            "url": self.url,
            "min_ms": min,
            "avg_ms": avg,
            "max_ms": max,
            "iterations": self.times.len(),
            "errors": self.errors,
            "cut": self.cut,
        }))
    }
}

impl BenchmarkTool {
    pub async fn run(&self) -> Result<CallToolResult, CallToolError> {
        let iterations = self.iterations.min(20) as usize;
        let url_list: Vec<&str> = self.urls.split(',').map(str::trim).collect();
        let client = get_client().await;

        let mut output = format!(
            "🚀 Benchmarking {} URLs, {} iterations each\n\n",
            url_list.len(),
            iterations
        );
        let mut structured_items: Vec<serde_json::Value> = Vec::new();

        for url in url_list {
            let mut result = UrlResult {
                url: url.to_owned(),
                times: Vec::with_capacity(iterations),
                errors: 0,
                cut: 0,
                iterations,
                first_error: None,
            };
            for _ in 0..iterations {
                let start = Instant::now();
                match client.fetch(url).await {
                    Ok(response) => {
                        // Read the way `fetch` reads: up to the size cap and no
                        // further. The sample is timed to the cap and counted as
                        // cut; a failed read still counts the sample (MIK-11469).
                        let read = nab::http_client::read_body_capped(
                            response,
                            nab::DEFAULT_MAX_BODY_SIZE,
                        )
                        .await;
                        if matches!(read, Ok((_, true))) {
                            result.cut += 1;
                        }
                        result.times.push(start.elapsed().as_secs_f64() * 1000.0);
                    }
                    Err(error) => {
                        result.errors += 1;
                        result.first_error.get_or_insert_with(|| error.to_string());
                    }
                }
            }
            output.push_str(&result.text());
            structured_items.extend(result.json());
        }

        let structured =
            build_structured([("results", serde_json::Value::Array(structured_items))]);
        let mut result = CallToolResult::text_content(vec![TextContent::from(output)]);
        result.structured_content = Some(structured);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::UrlResult;

    fn all_failed() -> UrlResult {
        UrlResult {
            url: "http://example.test/".to_owned(),
            times: Vec::new(),
            errors: 2,
            cut: 0,
            iterations: 2,
            first_error: Some("SSRF blocked: denied".to_owned()),
        }
    }

    /// A URL no sample of which succeeded still gets an outcome: the count and
    /// the first error, no timing, and a structured item with the count.
    #[test]
    fn a_url_with_no_successful_sample_is_still_reported() {
        let result = all_failed();
        let text = result.text();
        assert!(text.contains("http://example.test/"), "{text}");
        assert!(text.contains("no sample succeeded: 2 of 2"), "{text}");
        assert!(text.contains("SSRF blocked: denied"), "{text}");
        assert!(!text.contains("Avg:"), "{text}");
        let item = result.json().expect("a structured item");
        assert_eq!(item["errors"], 2, "{item}");
        assert_eq!(item["iterations"], 0, "{item}");
        assert!(item.get("avg_ms").is_none(), "{item}");
    }

    /// Timing comes from the successful samples only, the failed ones counted.
    #[test]
    fn timing_counts_only_the_successful_samples() {
        let result = UrlResult {
            url: "http://example.test/".to_owned(),
            times: vec![10.0, 30.0],
            errors: 1,
            cut: 0,
            iterations: 3,
            first_error: Some("boom".to_owned()),
        };
        let text = result.text();
        assert!(text.contains("Avg: 20.00ms"), "{text}");
        assert!(text.contains("Errors: 1"), "{text}");
        assert!(
            text.contains("boom"),
            "the first error is not shown: {text}"
        );
        let item = result.json().expect("a structured item");
        assert_eq!(item["iterations"], 2, "{item}");
        assert_eq!(item["errors"], 1, "{item}");
        assert_eq!(item["error"], "boom", "{item}");
    }
}
