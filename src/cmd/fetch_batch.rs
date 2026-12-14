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
        let sem = semaphore.clone();
        let lim = limiter.clone();
        let params = shared.clone();

        let handle = tokio::spawn(async move {
            let _permit = sem.acquire().await.unwrap();

            // Per-domain rate limiting: avoid hammering the same host.
            let domain = super::extract_domain(&url);
            lim.wait(&domain).await;

            fetch_one_batch_url(url, &params).await
        });

        handles.push(handle);
    }

    let mut results = Vec::new();
    for handle in handles {
        match handle.await {
            Ok(result) => results.push(result),
            Err(e) => results.push(serde_json::json!({"error": e.to_string()})),
        }
    }

    print_batch_results(&results, cfg.format, cfg.show_body, cfg.max_body);

    let success_count = results.iter().filter(|r| r.get("error").is_none()).count();
    diag!(
        "\n📦 Batch complete: {}/{} succeeded",
        success_count,
        results.len()
    );

    Ok(())
}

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

/// The request for one batch entry: the method, body, browser headers,
/// cookies, referer and the caller's own headers, on the entry's guarded client.
fn batch_request(
    client: &nab::AcceleratedClient,
    url: &str,
    params: &BatchRequestParams,
    profile_headers: reqwest::header::HeaderMap,
    cookie_header: &str,
) -> reqwest::RequestBuilder {
    let mut request = match params.method.to_uppercase().as_str() {
        "POST" => client.inner().post(url),
        "PUT" => client.inner().put(url),
        "PATCH" => client.inner().patch(url),
        "DELETE" => client.inner().delete(url),
        "HEAD" => client.inner().head(url),
        _ => client.inner().get(url),
    };

    if let Some(body_data) = &params.data {
        request = request.body(body_data.clone());
        if !params
            .custom_headers
            .iter()
            .any(|h| h.to_lowercase().starts_with("content-type"))
        {
            request = request.header("Content-Type", "application/json");
        }
    }

    request = request.headers(profile_headers);
    if !cookie_header.is_empty() {
        request = request.header("Cookie", cookie_header);
    }

    if params.auto_referer
        && let Some(referer) = super::build_referer(url)
    {
        request = request.header("Referer", referer);
    }

    for header_str in &params.custom_headers {
        let parts: Vec<&str> = header_str.splitn(2, ':').collect();
        if parts.len() == 2 {
            request = request.header(parts[0].trim(), parts[1].trim());
        }
    }
    request
}

/// Fetch a single URL in a batch context and return a JSON result.
async fn fetch_one_batch_url(url: String, params: &BatchRequestParams) -> serde_json::Value {
    // A batch never renders, and an X Article's text only exists after the
    // authed render: fail the entry with the remedy, before any request to
    // the site. `--raw-html` asks for the wire response and `-X HEAD` for
    // headers only; those are fetched as is.
    if let Some(error) = article_refusal(params, &url, &url) {
        return serde_json::json!({"url": url, "error": error});
    }

    let start = Instant::now();

    let client = match build_client(
        params.no_redirect,
        params.proxy.as_deref(),
        params.tor,
        &params.ssrf_policy,
    ) {
        Ok(c) => c,
        Err(e) => return serde_json::json!({"url": url, "error": e.to_string()}),
    };
    // The first URL is refused up front, with `nab fetch`'s message; every
    // connection and redirect hop after it is guarded by the client itself.
    if let Err(e) = client.check_url(&url) {
        return serde_json::json!({"url": url, "error": e.to_string()});
    }
    let profile = client.profile().await;

    let domain = super::extract_domain(&url);

    let cookie_header = super::resolve_cookie_header(&params.cookies, &domain);

    let request = batch_request(&client, &url, params, profile.to_headers(), &cookie_header);

    match request.send().await {
        Ok(response) => {
            // A link that only redirects to an X Article is the empty shell;
            // the wire response (`--raw-html`, `-X HEAD`) stays as sent.
            if let Some(error) = article_refusal(params, &url, response.url().as_str()) {
                return serde_json::json!({"url": url, "error": error});
            }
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
                    .convert_with_url(&body_bytes, &content_type, Some(&url))
                    .map_or_else(
                        |_| String::from_utf8_lossy(&body_bytes).to_string(),
                        |r| r.markdown,
                    )
            };
            let markdown =
                match nab::security::guard_fetch_output(&markdown, "cli_fetch_batch", &url) {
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
        // `{:#}` keeps the cause chain: an SSRF refusal is the cause of the
        // send error, and the bare error would hide it.
        Err(e) => serde_json::json!({"url": url, "error": format!("{:#}", anyhow::Error::from(e))}),
    }
}

/// The refusal for a batch entry that asked for, or landed on, an X Article it
/// cannot read, or `None`. A raw-HTML run or a HEAD request wants the wire
/// answer as it is, so those are never refused. The words are the shared
/// landing refusal's, so a redirect names where it went.
fn article_refusal(params: &BatchRequestParams, requested: &str, landed: &str) -> Option<String> {
    let wants_wire = params.raw_html || params.method.eq_ignore_ascii_case("HEAD");
    if wants_wire {
        return None;
    }
    super::refuse_article_landing(requested, landed)
        .err()
        .map(|refusal| refusal.to_string())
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

fn print_batch_compact(results: &[serde_json::Value]) {
    for r in results {
        if let Some(err) = r.get("error") {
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
        if let Some(err) = r.get("error") {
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

    /// An article entry is refused with the remedy; one that a redirect sent
    /// to an article says where, with the origin and id only. A raw-HTML run
    /// and a HEAD request are never refused.
    #[test]
    fn an_article_entry_is_refused_and_a_redirect_names_where_it_landed() {
        let direct = "https://x.com/i/article/9";
        let refused = article_refusal(&params(), direct, direct).expect("refused");
        assert_eq!(refused, nab::url_class::X_ARTICLE_REMEDY);

        let landed = "https://twitter.com/i/article/9?s=20&t=secret-token#frag";
        let moved = article_refusal(&params(), "https://t.co/abc", landed).expect("refused");
        assert!(
            moved.starts_with(nab::url_class::X_ARTICLE_REMEDY),
            "{moved}"
        );
        assert!(moved.contains("https://x.com/i/article/9"), "{moved}");
        assert!(!moved.contains("secret-token"), "{moved}");

        let mut raw = params();
        raw.raw_html = true;
        assert_eq!(article_refusal(&raw, direct, direct), None);
        let mut head = params();
        head.method = "HEAD".to_owned();
        assert_eq!(article_refusal(&head, direct, direct), None);
        assert_eq!(
            article_refusal(&params(), "https://example.com/", "https://example.com/"),
            None
        );
    }

    /// A listener standing for a protected target, and whether anything
    /// connected to it.
    async fn target() -> (TcpListener, std::net::SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("address");
        (listener, addr)
    }

    async fn untouched(listener: &TcpListener) -> bool {
        tokio::time::timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err()
    }

    #[tokio::test]
    async fn a_batch_entry_on_loopback_is_refused_and_never_reached() {
        let (listener, addr) = target().await;
        let entry = fetch_one_batch_url(format!("http://{addr}/"), &params()).await;
        let error = entry["error"].as_str().expect("the entry carries an error");
        assert!(error.contains("denied range"), "{entry}");
        assert!(untouched(&listener).await, "the target was reached");
    }

    #[tokio::test]
    async fn a_batch_entry_on_the_metadata_address_is_refused() {
        let entry = fetch_one_batch_url(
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
        let entry = fetch_one_batch_url(format!("http://{addr}/"), &post).await;
        assert!(entry["error"].is_string(), "{entry}");
        assert!(untouched(&listener).await, "the target was reached");
    }
}
