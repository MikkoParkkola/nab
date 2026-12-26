// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Reads one JSON page per line, `{"url", "html"}`, and answers each with
//! `[markdown, milliseconds]`. Used by `benches/page_bench`.

use nab::content::html::html_to_markdown_with_url;
use serde_json::{Value, json};
use std::time::Instant;

fn main() -> anyhow::Result<()> {
    for page in std::io::stdin().lines() {
        let page: Value = serde_json::from_str(&page?)?;
        let html = page["html"].as_str().unwrap_or_default();
        let started = Instant::now();
        let markdown = html_to_markdown_with_url(html, page["url"].as_str());
        println!(
            "{}",
            json!([markdown, started.elapsed().as_secs_f64() * 1e3])
        );
    }
    Ok(())
}
