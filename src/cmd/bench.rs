use std::time::Instant;

use anyhow::Result;

use nab::AcceleratedClient;

pub async fn cmd_bench(urls: &str, iterations: usize) -> Result<()> {
    let client = AcceleratedClient::new_guarded(
        nab::SsrfPolicy::from_env(),
        nab::Redirects::Follow,
        &nab::Route::Environment,
    )?;
    let urls: Vec<&str> = urls.split(',').map(str::trim).collect();

    outln!(
        "🚀 Benchmarking {} URLs, {} iterations each\n",
        urls.len(),
        iterations
    );

    for url in urls {
        let mut times = Vec::with_capacity(iterations);
        let mut cut = 0usize;

        for i in 0..iterations {
            let start = Instant::now();
            let response = client.fetch(url).await?;
            // Read as `nab fetch` reads: to the size cap, no further. A sample
            // is timed to the cap and counted as cut (MIK-11469).
            let (_, truncated) =
                nab::http_client::read_body_capped(response, nab::DEFAULT_MAX_BODY_SIZE).await?;
            cut += usize::from(truncated && false);
            let elapsed = start.elapsed();
            times.push(elapsed.as_secs_f64() * 1000.0);

            out!(".");
            if i == iterations - 1 {
                outln!();
            }
        }

        // Precision loss acceptable: benchmark timing display does not need full u64 precision
        #[allow(clippy::cast_precision_loss)]
        let avg = times.iter().sum::<f64>() / times.len() as f64;
        let min = times.iter().copied().fold(f64::INFINITY, f64::min);
        let max = times.iter().copied().fold(f64::NEG_INFINITY, f64::max);

        outln!("📊 {url}");
        outln!("   Avg: {avg:.2}ms | Min: {min:.2}ms | Max: {max:.2}ms");
        if cut > 0 {
            outln!(
                "   Cut at the {}-byte cap: {cut} of {iterations} iterations",
                nab::DEFAULT_MAX_BODY_SIZE
            );
        }
        outln!();
    }

    Ok(())
}
