//! Batch URL fetching for the `nab fetch --batch` flag.
//!
//! Supports per-domain rate limiting to avoid triggering anti-bot protections
//! while maximising throughput across different domains.

use std::time::{Duration, Instant};

use anyhow::Result;

use nab::content::ContentRouter;
use nab::content::budget::{max_tokens_with_output_headroom, truncate_to_budget};
use nab::content::html::HtmlConversionOptions;
use nab::rate_limit::DomainRateLimiter;
use nab::robots::{Hooks, Reason, RobotsCache, Sent, fetch_robots, send_checked};

use super::fetch::{FetchConfig, build_client};
use crate::OutputFormat;

/// Default minimum delay between requests to the same domain (milliseconds).
const DEFAULT_DOMAIN_DELAY_MS: u64 = 200;

/// Fetch URLs from a file in parallel and print results.
pub async fn cmd_fetch_batch(cfg: &FetchConfig) -> Result<()> {
    use std::sync::Arc;
    use tokio::sync::Semaphore;

    let file_path = cfg
        .batch_file
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("--batch requires a file path"))?;
    let contents = std::fs::read_to_string(file_path)
        .map_err(|e| anyhow::anyhow!("Failed to read batch file '{file_path}': {e}"))?;

    let urls: Vec<String> = contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(String::from)
        .collect();

    if urls.is_empty() {
        anyhow::bail!("No URLs found in batch file: {file_path}");
    }

    diag!(
        "📦 Batch fetching {} URLs (concurrency: {})",
        urls.len(),
        cfg.parallel
    );

    let semaphore = Arc::new(Semaphore::new(cfg.parallel));
    let limiter = Arc::new(DomainRateLimiter::new(Duration::from_millis(
        DEFAULT_DOMAIN_DELAY_MS,
    )));
    let mut handles = Vec::new();

    // One robots.txt answer per origin for the whole run, an unreachable one
    // included: the run does not ask a server that failed once again.
    let run = Duration::from_hours(24);
    let gate = Arc::new(Gate {
        semaphore,
        limiter,
        robots: RobotsCache::new(run, run),
    });

    let shared = std::sync::Arc::new(BatchRequestParams {
        cookies: cfg.cookies.clone(),
        method: cfg.method.clone(),
        data: cfg.data.clone(),
        custom_headers: cfg.custom_headers.clone(),
        proxy: cfg.proxy.clone(),
        tor: cfg.tor,
        no_redirect: cfg.no_redirect,
        auto_referer: cfg.auto_referer,
        raw_html: cfg.raw_html,
        html_options: cfg.html_options,
        max_output_tokens: cfg.max_output_tokens,
        ssrf_policy: cfg.ssrf_policy.clone(),
    });

    for url in urls {
        let gate = gate.clone();
        let params = shared.clone();
        handles.push(tokio::spawn(async move {
            fetch_one_batch_url(url, &params, &gate).await
        }));
    }

    let mut results = Vec::new();
    for handle in handles {
        match handle.await {
            Ok(result) => results.push(result),
            Err(e) => results.push(serde_json::json!({"error": e.to_string()})),
        }
    }

    print_batch_results(&results, cfg.format, cfg.show_body, cfg.max_body);

    let skipped_count = results
        .iter()
        .filter(|r| r.get("skipped").is_some())
        .count();
    let success_count = results
        .iter()
        .filter(|r| r.get("error").is_none() && r.get("skipped").is_none())
        .count();
    diag!(
        "\n📦 Batch complete: {}/{} succeeded, {} skipped",
        success_count,
        results.len(),
        skipped_count
    );

    Ok(())
}

/// What the batch tasks share: the concurrency limit, the per-domain pacing
/// and the robots.txt answers.
struct Gate {
    semaphore: std::sync::Arc<tokio::sync::Semaphore>,
    limiter: std::sync::Arc<DomainRateLimiter>,
    robots: RobotsCache,
}

/// The robots.txt token batch fetches go by (`nab-watch` is the watcher's).
const ROBOTS_AGENT: &str = "nab";

/// The most redirects a batch entry follows (reqwest's default).
const MAX_REDIRECTS: usize = 10;

/// Shared request parameters cloned once and shared across batch tasks via `Arc`.
#[allow(clippy::struct_excessive_bools)] // Subset of CLI flags for batch requests
struct BatchRequestParams {
    cookies: String,
    method: String,
    data: Option<String>,
    custom_headers: Vec<String>,
    proxy: Option<String>,
    tor: bool,
    no_redirect: bool,
    auto_referer: bool,
    raw_html: bool,
    html_options: HtmlConversionOptions,
    max_output_tokens: Option<usize>,
    /// The SSRF policy every entry's client is guarded with (MIK-11358).
    ssrf_policy: nab::SsrfPolicy,
}

/// Fetch a single URL in a batch context and return a JSON result.
async fn fetch_one_batch_url(
    url: String,
    params: &BatchRequestParams,
    gate: &Gate,
) -> serde_json::Value {
    // A batch never renders, and an X Article's text only exists after the
    // authed render: fail the entry with the remedy, before any request to
    // the site. `--raw-html` asks for the wire response and `-X HEAD` for
    // headers only; those are fetched as is.
    if !params.raw_html
        && !params.method.eq_ignore_ascii_case("HEAD")
        && nab::url_class::is_x_article_url(&url)
    {
        return serde_json::json!({"url": url, "error": x_article_batch_error()});
    }

    // Redirects are followed here, one hop at a time, so robots.txt is read
    // for each target (`--no-redirect` returns the 3xx as is). The client is
    // guarded all the same (MIK-11358): a first URL it refuses ends the entry
    // before any request, and every redirect target is vetted the same way.
    let client = match build_client(
        true,
        params.proxy.as_deref(),
        params.tor,
        &params.ssrf_policy,
    ) {
        Ok(c) => c,
        Err(e) => return serde_json::json!({"url": url, "error": e.to_string()}),
    };
    if let Err(e) = client.check_url(&url) {
        return serde_json::json!({"url": url, "error": e.to_string()});
    }
    let vet = |next: &str| client.check_url(next);
    let pace = |target: String| async move {
        gate.limiter.wait(&super::extract_domain(&target)).await;
    };

    // robots.txt is asked before the entry takes a page slot.
    let http = client.inner();
    let verdict = gate
        .robots
        .check(&url, ROBOTS_AGENT, |robots_url| async move {
            pace(robots_url.clone()).await;
            fetch_robots(http, &robots_url, &vet).await
        })
        .await;
    if let nab::robots::Verdict::Skipped(reason) = verdict {
        return skipped_entry(&url, &url, reason);
    }
    let Ok(_permit) = gate.semaphore.acquire().await else {
        return serde_json::json!({"url": url, "error": "batch stopped"});
    };

    let start = Instant::now();
    let profile = client.profile().await;
    let domain = super::extract_domain(&url);
    let cookie_header = super::resolve_cookie_header(&params.cookies, &domain);
    let max_redirects = if params.no_redirect { 0 } else { MAX_REDIRECTS };

    let build = |target: &str, hop: nab::robots::Hop| {
        hop_request(
            client.inner(),
            params,
            &profile,
            &cookie_header,
            target,
            hop,
        )
    };

    let sent = send_checked(
        &gate.robots,
        ROBOTS_AGENT,
        client.inner(),
        &url,
        max_redirects,
        build,
        Hooks { pace, vet },
    )
    .await;

    match sent {
        Sent::Skipped {
            url: target,
            reason,
        } => skipped_entry(&url, &target, reason),
        Sent::Response(response) => response_entry(response, &url, params, start).await,
        // `{:#}` keeps the cause chain: an SSRF refusal is the cause of the
        // send error, and the bare error would hide it.
        Sent::Failed(e) => serde_json::json!({"url": url, "error": format!("{e:#}")}),
    }
}

/// The request for one hop of a batch entry. A redirect that is not 307/308
/// is a plain GET; credentials travel only to the origin they were meant for.
fn hop_request(
    client: &reqwest::Client,
    params: &BatchRequestParams,
    profile: &nab::BrowserProfile,
    cookie_header: &str,
    target: &str,
    hop: nab::robots::Hop,
) -> reqwest::RequestBuilder {
    let method = if hop.keep_method {
        params.method.to_uppercase()
    } else {
        "GET".to_string()
    };
    let mut request = match method.as_str() {
        "POST" => client.post(target),
        "PUT" => client.put(target),
        "PATCH" => client.patch(target),
        "DELETE" => client.delete(target),
        "HEAD" => client.head(target),
        _ => client.get(target),
    };

    if let Some(body_data) = params.data.as_ref().filter(|_| hop.keep_method) {
        request = request.body(body_data.clone());
        if !params
            .custom_headers
            .iter()
            .any(|h| h.to_lowercase().starts_with("content-type"))
        {
            request = request.header("Content-Type", "application/json");
        }
    }

    request = request.headers(profile.to_headers());
    if !cookie_header.is_empty() && hop.same_origin {
        request = request.header("Cookie", cookie_header);
    }

    if params.auto_referer
        && let Some(referer) = super::build_referer(target)
    {
        request = request.header("Referer", referer);
    }

    for header_str in &params.custom_headers {
        let parts: Vec<&str> = header_str.splitn(2, ':').collect();
        if parts.len() == 2 {
            let name = parts[0].trim();
            let private = ["cookie", "authorization", "proxy-authorization"]
                .iter()
                .any(|p| name.eq_ignore_ascii_case(p));
            if hop.same_origin || !private {
                request = request.header(name, parts[1].trim());
            }
        }
    }
    request
}

/// The JSON entry for a response that came back.
async fn response_entry(
    response: reqwest::Response,
    url: &str,
    params: &BatchRequestParams,
    start: Instant,
) -> serde_json::Value {
    let elapsed = start.elapsed();
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("text/html")
        .to_string();

    let body_bytes = response.bytes().await.unwrap_or_default();
    let body_len = body_bytes.len();
    let raw_text = String::from_utf8_lossy(&body_bytes).to_string();

    let markdown = if params.raw_html {
        raw_text
    } else {
        let router = ContentRouter::with_html_options(params.html_options);
        router
            .convert_with_url(&body_bytes, &content_type, Some(url))
            .map_or_else(
                |_| String::from_utf8_lossy(&body_bytes).to_string(),
                |r| r.markdown,
            )
    };
    let markdown = match nab::security::guard_fetch_output(&markdown, "cli_fetch_batch", url) {
        Ok(markdown) => markdown,
        Err(e) => return serde_json::json!({"url": url, "error": e.to_string()}),
    };
    let markdown = apply_output_token_budget(&markdown, params.max_output_tokens);

    let title = extract_title_from_bytes(&body_bytes);
    let metadata = serde_json::json!({
        "title": title,
        "content_length": body_len,
        "content_type": content_type,
    });

    serde_json::json!({
        "url": url,
        "status": status,
        "content_type": content_type,
        "markdown": markdown,
        "metadata": metadata,
        "elapsed_ms": (elapsed.as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
    })
}

/// A batch entry for a URL robots.txt kept from being requested. `target` is
/// the URL that was refused: the entry's own, or a redirect's.
fn skipped_entry(url: &str, target: &str, reason: Reason) -> serde_json::Value {
    let skipped = match reason {
        Reason::Disallowed => "robots.txt",
        Reason::Unreachable => "robots.txt unreachable",
    };
    let mut entry = serde_json::json!({"url": url, "status": null, "skipped": skipped});
    if target != url {
        entry["target"] = target.into();
    }
    entry
}

/// Why a batch cannot read an X Article: without the `browser` feature the
/// shared remedy; with it, the render runs one URL at a time.
fn x_article_batch_error() -> &'static str {
    if cfg!(feature = "browser") {
        "X Articles need the authed browser render, which runs one URL at a time; \
         fetch this one on its own, without --batch."
    } else {
        super::fetch::X_ARTICLE_NEEDS_BROWSER
    }
}

fn apply_output_token_budget(markdown: &str, max_output_tokens: Option<usize>) -> String {
    let Some(max_tokens) = max_output_tokens else {
        return markdown.to_string();
    };
    let content_budget = max_tokens_with_output_headroom(max_tokens);
    truncate_to_budget(markdown, Some(content_budget)).markdown
}

/// Extract `<title>` from raw HTML bytes.
fn extract_title_from_bytes(bytes: &bytes::Bytes) -> Option<String> {
    let html = String::from_utf8_lossy(bytes);
    let doc = scraper::Html::parse_document(&html);
    let sel = scraper::Selector::parse("title").ok()?;
    doc.select(&sel)
        .next()
        .map(|el| el.text().collect::<String>().trim().to_string())
}

/// Print batch results according to format.
fn print_batch_results(
    results: &[serde_json::Value],
    format: OutputFormat,
    show_body: bool,
    max_body: usize,
) {
    match format {
        OutputFormat::Json => {
            outln!("{}", serde_json::to_string(results).unwrap_or_default());
        }
        OutputFormat::Compact => print_batch_compact(results),
        OutputFormat::Full => print_batch_full(results, show_body, max_body),
    }
}

/// `skipped (robots.txt): <url>` for a skipped entry, with the redirect target
/// when that is what robots.txt refused.
fn skipped_line(entry: &serde_json::Value) -> Option<String> {
    let why = entry.get("skipped")?.as_str()?;
    let url = entry.get("url").and_then(|u| u.as_str()).unwrap_or("?");
    Some(match entry.get("target").and_then(|t| t.as_str()) {
        Some(target) => format!("skipped ({why}): {url} -> {target}"),
        None => format!("skipped ({why}): {url}"),
    })
}

fn print_batch_compact(results: &[serde_json::Value]) {
    for r in results {
        if let Some(line) = skipped_line(r) {
            outln!("{line}");
        } else if let Some(err) = r.get("error") {
            outln!(
                "ERR {} {}",
                r.get("url").and_then(|u| u.as_str()).unwrap_or("?"),
                err
            );
        } else {
            outln!(
                "{} {}B {:.0}ms {}",
                r.get("status")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                r.get("metadata")
                    .and_then(|m| m.get("content_length"))
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                r.get("elapsed_ms")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0),
                r.get("url").and_then(|u| u.as_str()).unwrap_or("?"),
            );
        }
    }
}

fn print_batch_full(results: &[serde_json::Value], show_body: bool, max_body: usize) {
    for r in results {
        if let Some(line) = skipped_line(r) {
            outln!("\n⏭️  {line}");
        } else if let Some(err) = r.get("error") {
            outln!(
                "\n❌ {} - {}",
                r.get("url").and_then(|u| u.as_str()).unwrap_or("?"),
                err
            );
        } else {
            outln!(
                "\n🌐 {} [{} {:.0}ms]",
                r.get("url").and_then(|u| u.as_str()).unwrap_or("?"),
                r.get("status")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                r.get("elapsed_ms")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0),
            );
            if show_body && let Some(md) = r.get("markdown").and_then(|m| m.as_str()) {
                if max_body > 0 && md.len() > max_body {
                    // Find char boundary at or before limit (UTF-8 safe)
                    let at = md.floor_char_boundary(max_body);
                    outln!("{}", &md[..at]);
                } else {
                    outln!("{md}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::net::TcpListener;

    fn params() -> BatchRequestParams {
        BatchRequestParams {
            cookies: "none".to_owned(),
            method: "GET".to_owned(),
            data: None,
            custom_headers: Vec::new(),
            proxy: None,
            tor: false,
            no_redirect: false,
            auto_referer: false,
            raw_html: false,
            html_options: HtmlConversionOptions::default(),
            max_output_tokens: None,
            ssrf_policy: nab::SsrfPolicy::deny_all(),
        }
    }

    /// A listener standing for a protected target, and whether anything
    /// connected to it.
    async fn target() -> (TcpListener, std::net::SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("address");
        (listener, addr)
    }

    /// One entry through a fresh gate (no pacing, nothing cached).
    async fn entry_for(url: String, params: &BatchRequestParams) -> serde_json::Value {
        let gate = Gate {
            semaphore: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            limiter: std::sync::Arc::new(DomainRateLimiter::new(Duration::ZERO)),
            robots: RobotsCache::new(Duration::ZERO, Duration::ZERO),
        };
        fetch_one_batch_url(url, params, &gate).await
    }

    async fn untouched(listener: &TcpListener) -> bool {
        tokio::time::timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err()
    }

    #[tokio::test]
    async fn a_batch_entry_on_loopback_is_refused_and_never_reached() {
        let (listener, addr) = target().await;
        let entry = entry_for(format!("http://{addr}/"), &params()).await;
        let error = entry["error"].as_str().expect("the entry carries an error");
        assert!(error.contains("denied range"), "{entry}");
        assert!(untouched(&listener).await, "the target was reached");
    }

    #[tokio::test]
    async fn a_batch_entry_on_the_metadata_address_is_refused() {
        let entry = entry_for(
            "http://169.254.169.254/latest/meta-data/".to_owned(),
            &params(),
        )
        .await;
        let error = entry["error"].as_str().expect("the entry carries an error");
        assert!(error.contains("denied range"), "{entry}");
    }

    #[tokio::test]
    async fn a_batch_entry_posting_to_loopback_is_refused_and_never_reached() {
        let (listener, addr) = target().await;
        let mut post = params();
        post.method = "POST".to_owned();
        post.data = Some("{}".to_owned());
        let entry = entry_for(format!("http://{addr}/"), &post).await;
        assert!(entry["error"].is_string(), "{entry}");
        assert!(untouched(&listener).await, "the target was reached");
    }
}
