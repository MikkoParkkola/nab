// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
use std::time::Instant;

use anyhow::{Result, bail};

use nab::AcceleratedClient;

/// The options of one benchmark sample: a checked request that follows what the
/// old plain client followed (10 hops), under the client's own address policy,
/// reads to the 10 MiB cap and asks for no Markdown.
///
/// A copy of `sample_options` in `src/bin/mcp_server/tools/benchmark.rs`: the
/// CLI and the MCP server are separate crates and no public item carries it
/// across. Edit both together.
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

pub async fn cmd_bench(urls: &str, iterations: usize) -> Result<()> {
    let client = AcceleratedClient::new_guarded(
        nab::SsrfPolicy::from_env(),
        nab::Redirects::Follow,
        &nab::Route::Environment,
    )?;
    let urls: Vec<&str> = urls.split(',').map(str::trim).collect();

    outln!(
        "🚀 Benchmarking {} URLs, {} iterations each (each sample is a checked request on a fresh connection)\n",
        urls.len(),
        iterations
    );

    let mut without_success = 0usize;
    for url in urls {
        let mut times = Vec::with_capacity(iterations);
        let mut cut = 0usize;
        let mut errors = 0usize;
        let mut first_error: Option<String> = None;

        for i in 0..iterations {
            let start = Instant::now();
            // Read as `nab fetch` reads: to the size cap, no further. A sample
            // is timed to the cap and counted as cut (MIK-11469). A sample the
            // address policy refuses, or that fails, is counted, not fatal.
            match client.request_safe(url, sample_options()).await {
                Ok(response) => {
                    cut += usize::from(response.truncated);
                    times.push(start.elapsed().as_secs_f64() * 1000.0);
                }
                Err(error) => {
                    errors += 1;
                    first_error.get_or_insert_with(|| {
                        super::cli_error::shown_error_text(&format!("{error:#}"))
                    });
                }
            }

            out!(".");
            if i == iterations - 1 {
                outln!();
            }
        }

        outln!("📊 {url}");
        if times.is_empty() {
            without_success += 1;
            outln!(
                "   no sample succeeded: {errors} of {iterations} ({})",
                first_error.as_deref().unwrap_or("none was run")
            );
            outln!();
            continue;
        }

        // Precision loss acceptable: benchmark timing display does not need full u64 precision
        #[allow(clippy::cast_precision_loss)]
        let avg = times.iter().sum::<f64>() / times.len() as f64;
        let min = times.iter().copied().fold(f64::INFINITY, f64::min);
        let max = times.iter().copied().fold(f64::NEG_INFINITY, f64::max);

        outln!("   Avg: {avg:.2}ms | Min: {min:.2}ms | Max: {max:.2}ms");
        if errors > 0 {
            outln!(
                "   {errors} of {iterations} samples failed ({})",
                first_error.as_deref().unwrap_or_default()
            );
        }
        if cut > 0 {
            outln!(
                "   Cut at the {}-byte cap: {cut} of {iterations} iterations",
                nab::DEFAULT_MAX_BODY_SIZE
            );
        }
        outln!();
    }

    if without_success > 0 {
        bail!("{without_success} URL(s) had no successful sample");
    }
    Ok(())
}
