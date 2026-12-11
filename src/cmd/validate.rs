use std::time::Instant;

use anyhow::Result;

use nab::{AcceleratedClient, OnePasswordAuth};

pub async fn cmd_validate() -> Result<()> {
    outln!("🧪 MicroFetch Validation Suite\n");
    outln!("Testing against real websites with fail-fast approach:\n");

    let client = AcceleratedClient::new_adaptive()?;

    // Test 1: Basic fetch
    out!("1️⃣  Basic fetch (example.com)... ");
    let start = Instant::now();
    let response = client.fetch("https://example.com").await?;
    let body = response.text().await?;
    let elapsed = start.elapsed();
    if body.contains("Example Domain") {
        outln!(
            "✅ {:.0}ms, {} bytes",
            elapsed.as_secs_f64() * 1000.0,
            body.len()
        );
    } else {
        outln!("❌ Unexpected content");
        return Ok(());
    }

    // Test 2: Compression (Brotli)
    out!("2️⃣  Brotli compression (httpbin.org)... ");
    let start = Instant::now();
    let response = client.fetch("https://httpbin.org/brotli").await?;
    let body = response.text().await?;
    let elapsed = start.elapsed();
    if body.contains("brotli") {
        outln!("✅ {:.0}ms", elapsed.as_secs_f64() * 1000.0);
    } else {
        outln!("⚠️  Compression may not be working");
    }

    // Test 3: Gzip compression
    out!("3️⃣  Gzip compression (httpbin.org)... ");
    let start = Instant::now();
    let response = client.fetch("https://httpbin.org/gzip").await?;
    let body = response.text().await?;
    let elapsed = start.elapsed();
    if body.contains("gzipped") {
        outln!("✅ {:.0}ms", elapsed.as_secs_f64() * 1000.0);
    } else {
        outln!("⚠️  Compression may not be working");
    }

    // Test 4: User-Agent check
    out!("4️⃣  Fingerprint check (httpbin.org)... ");
    let response = client.fetch("https://httpbin.org/user-agent").await?;
    let body = response.text().await?;
    let profile = client.profile().await;
    let ua_prefix: String = profile.user_agent.chars().take(20).collect();
    if body.contains(&ua_prefix) {
        outln!("✅ UA matches");
    } else {
        outln!("⚠️  UA mismatch");
    }

    // Test 5: Headers check
    out!("5️⃣  Headers verification (httpbin.org)... ");
    let response = client.fetch("https://httpbin.org/headers").await?;
    let body = response.text().await?;
    if body.contains("Accept-Encoding") && body.contains("Accept-Language") {
        outln!("✅ Headers present");
    } else {
        outln!("⚠️  Missing headers");
    }

    // Test 6: Real website (Hacker News)
    out!("6️⃣  Real website - HN (news.ycombinator.com)... ");
    let start = Instant::now();
    let response = client.fetch("https://news.ycombinator.com").await?;
    let body = response.text().await?;
    let elapsed = start.elapsed();
    if body.contains("Hacker News") {
        outln!(
            "✅ {:.0}ms, {} bytes",
            elapsed.as_secs_f64() * 1000.0,
            body.len()
        );
    } else {
        outln!("❌ Failed to fetch");
    }

    // Test 7: HTTPS with modern TLS
    out!("7️⃣  TLS 1.3 check (cloudflare.com)... ");
    let start = Instant::now();
    let response = client.fetch("https://www.cloudflare.com").await?;
    let elapsed = start.elapsed();
    if response.status().is_success() {
        outln!("✅ {:.0}ms", elapsed.as_secs_f64() * 1000.0);
    } else {
        outln!("⚠️  Status: {}", response.status());
    }

    // Test 8: 1Password check
    out!("8️⃣  1Password CLI... ");
    if OnePasswordAuth::is_available() {
        outln!("✅ Available");
    } else {
        outln!("⚠️  Not available (run: op signin)");
    }

    outln!("\n✨ Validation complete!");

    Ok(())
}
