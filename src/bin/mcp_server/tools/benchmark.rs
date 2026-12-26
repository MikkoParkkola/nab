// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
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
    iterations: usize,
    /// The error text of the first failed sample.
    first_error: Option<String>,
}

impl UrlResult {
    /// The lines this URL adds to the text answer: its timing, or, when no
    /// sample succeeded, how many failed and why.
    fn text(&self) -> String {
        let mut out = String::new();
        if self.times.is_empty() {
            let _ = writeln!(out, "📊 {}", self.url);
            let _ = writeln!(
                out,
                "   no sample succeeded: {} of {} ({})",
                self.errors,
                self.iterations,
                self.first_error.as_deref().unwrap_or("none was run")
            );
            out.push('\n');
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
        if let Some(error) = &self.first_error {
            let _ = writeln!(
                out,
                "   {} of {} samples failed ({error})",
                self.errors, self.iterations
            );
        }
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

    /// The structured item for this URL; with no successful sample it has the
    /// failure count and no timing.
    fn json(&self) -> serde_json::Value {
        if self.times.is_empty() {
            return serde_json::json!({
                "url": self.url,
                "iterations": 0,
                "errors": self.errors,
                "cut": self.cut,
                "error": self.first_error,
            });
        }
        let count = f64::from(u32::try_from(self.times.len()).unwrap_or(u32::MAX));
        let avg = self.times.iter().sum::<f64>() / count;
        let min = self.times.iter().copied().fold(f64::INFINITY, f64::min);
        let max = self.times.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        serde_json::json!({
            "url": self.url,
            "min_ms": min,
            "avg_ms": avg,
            "max_ms": max,
            "iterations": self.times.len(),
            "errors": self.errors,
            "cut": self.cut,
            "error": self.first_error,
        })
    }
}

impl BenchmarkTool {
    pub async fn run(&self) -> Result<CallToolResult, CallToolError> {
        let iterations = self.iterations.min(20) as usize;
        let url_list: Vec<&str> = self.urls.split(',').map(str::trim).collect();
        let client = get_client().await;

        let mut output = format!(
            "🚀 Benchmarking {} URLs, {} iterations each (each sample is a checked request on a fresh connection)\n\n",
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
                match client.request_safe(url, sample_options()).await {
                    Ok(response) => {
                        result.cut += u32::from(response.truncated);
                        result.times.push(start.elapsed().as_secs_f64() * 1000.0);
                    }
                    Err(error) => {
                        result.errors += 1;
                        result
                            .first_error
                            .get_or_insert_with(|| shown_first_error(&error));
                    }
                }
            }
            output.push_str(&result.text());
            structured_items.push(result.json());
        }

        let structured =
            build_structured([("results", serde_json::Value::Array(structured_items))]);
        let mut result = CallToolResult::text_content(vec![TextContent::from(output)]);
        result.structured_content = Some(structured);
        Ok(result)
    }
}

/// The error of a failed sample as the answer may carry it: through the
/// helper every MCP tool error passes (URLs reduced to their origin, the text
/// screened), since the text and the structured item both return it.
fn shown_first_error(error: &anyhow::Error) -> String {
    crate::shown_error(&CallToolError::from_message(format!("{error:#}"))).to_string()
}

/// The options of one benchmark sample: a checked request that follows ten
/// hops as the old plain client did, under the address policy from the
/// environment, reads to the 10 MiB cap and asks for no Markdown.
///
/// Mirrors `sample_options` in `src/cmd/bench.rs`; the two binaries share no
/// code, so keep them in step by hand.
fn sample_options() -> nab::SafeRequestOptions {
    nab::SafeRequestOptions {
        config: nab::SafeFetchConfig {
            max_redirects: 10,
            max_body_size: nab::DEFAULT_MAX_BODY_SIZE,
            prefer_markdown: false,
        },
        ssrf_policy: nab::SsrfPolicy::from_env(),
        ..nab::SafeRequestOptions::default()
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
        let item = result.json();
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
        let item = result.json();
        assert_eq!(item["iterations"], 2, "{item}");
        assert_eq!(item["errors"], 1, "{item}");
        assert_eq!(item["error"], "boom", "{item}");
    }

    /// The first error of a failed sample can hold the address it went to,
    /// signed. The text answer and the structured item both show the origin
    /// only (MIK-11395).
    #[test]
    fn the_first_error_shows_an_origin_not_a_signed_address() {
        let error = anyhow::anyhow!(
            "error sending request for url (https://files.example.test/a/b?token=SECRET-11482)"
        );
        for times in [Vec::new(), vec![12.0]] {
            let result = UrlResult {
                url: "https://listed.example.test/".to_owned(),
                times,
                errors: 1,
                cut: 0,
                iterations: 2,
                first_error: Some(super::shown_first_error(&error)),
            };
            let (text, item) = (result.text(), result.json());
            // The failure itself, not the URL line above it: each keeps the
            // message and the origin, and has no path and no token.
            let line = text
                .lines()
                .find(|line| line.contains("of 2"))
                .unwrap_or_else(|| panic!("no failure line: {text}"));
            let field = item["error"]
                .as_str()
                .unwrap_or_else(|| panic!("no error field: {item}"));
            for shown in [line, field] {
                assert!(shown.contains("error sending request"), "{shown}");
                assert!(shown.contains("https://files.example.test"), "{shown}");
                assert!(!shown.contains("SECRET-11482"), "{shown}");
                assert!(!shown.contains("/a/b"), "{shown}");
            }
        }
    }
}
