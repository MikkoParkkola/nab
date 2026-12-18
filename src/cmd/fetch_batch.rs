//! Batch URL fetching for the `nab fetch --batch` flag.
//!
//! Supports per-domain rate limiting to avoid triggering anti-bot protections
//! while maximising throughput across different domains.

use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use bytes::Bytes;
use reqwest::Method;

use nab::content::ContentRouter;
use nab::content::html::HtmlConversionOptions;
use nab::rate_limit::DomainRateLimiter;
use nab::robots::{Checked, Reason, RobotsCache, fetch_checked};
use nab::{SafeFetchConfig, SafeFetchResponse, SafeRequestOptions};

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

    // A robots.txt answer is kept for the whole run, an unreachable one
    // included, so the run does not ask a server that failed once again. The
    // cache holds at most 4096 origins: past that, an origin it dropped is
    // asked again.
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

    // Entries are numbered from 1 in the order of the list: the number labels
    // an entry's warnings on the shared stderr (never its URL, which can hold a
    // credential or a signed query).
    for (position, url) in urls.into_iter().enumerate() {
        let gate = gate.clone();
        let params = shared.clone();
        let index = position + 1;
        handles.push(tokio::spawn(async move {
            fetch_one_batch_url(url, index, &params, &gate).await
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
    // The skipped count shows only when something was skipped, so a run with
    // no robots.txt refusals keeps the line it always had.
    let skipped_note = if skipped_count == 0 {
        String::new()
    } else {
        format!(", {skipped_count} skipped")
    };
    diag!(
        "\n📦 Batch complete: {}/{} succeeded{skipped_note}",
        success_count,
        results.len(),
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
const MAX_REDIRECTS: u32 = 10;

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

/// Fetch a single URL in a batch context and return a JSON result. `index` is
/// the entry's number in the list, counted from 1.
async fn fetch_one_batch_url(
    url: String,
    index: usize,
    params: &BatchRequestParams,
    gate: &Gate,
) -> serde_json::Value {
    // A batch never renders, and an X Article's text only exists after the
    // authed render: fail the entry with the remedy, before any request to
    // the site. `--raw-html` asks for the wire response and `-X HEAD` for
    // headers only; those are fetched as is.
    if let Some(error) = article_refusal(params, &url, &url) {
        return serde_json::json!({"url": url, "error": error});
    }

    // The permit comes first: `--parallel` bounds every request of the run,
    // robots.txt lookups included.
    let Ok(_permit) = gate.semaphore.acquire().await else {
        return serde_json::json!({"url": url, "error": "batch stopped"});
    };
    let start = Instant::now();
    let (client, options) = match prepare(&url, params).await {
        Ok(prepared) => prepared,
        Err(e) => return serde_json::json!({"url": url, "error": format!("{e:#}")}),
    };
    let limiter = std::sync::Arc::clone(&gate.limiter);
    let pace = move |hop: &url::Url| -> futures::future::BoxFuture<'static, ()> {
        let domain = super::extract_domain(hop.as_str());
        let limiter = std::sync::Arc::clone(&limiter);
        Box::pin(async move { limiter.wait(&domain).await })
    };

    match fetch_checked(
        &client,
        &gate.robots,
        ROBOTS_AGENT,
        &url,
        options,
        &pace,
        None,
    )
    .await
    {
        Ok(Checked::Fetched(response)) => {
            response_entry(response, &url, index, params, start).await
        }
        Ok(Checked::Skipped {
            url: target,
            reason,
        }) => skipped_entry(&url, &target, reason),
        // `{:#}` keeps the cause chain: an SSRF refusal is the cause of the
        // send error, and the bare error would hide it.
        Err(e) => serde_json::json!({"url": url, "error": format!("{e:#}")}),
    }
}

/// The guarded client of one entry and the request it sends: the method, the
/// body, browser headers, cookies, referer and the caller's own headers.
/// Which of them travel across origins on a redirect is `request_safe`'s call.
async fn prepare(
    url: &str,
    params: &BatchRequestParams,
) -> Result<(nab::AcceleratedClient, SafeRequestOptions)> {
    use reqwest::header::{CONTENT_TYPE, COOKIE, HeaderName, HeaderValue, REFERER};

    let client = build_client(
        true,
        params.proxy.as_deref(),
        params.tor,
        &params.ssrf_policy,
    )?;
    let mut headers = client.profile().await.to_headers();
    let cookie = super::resolve_cookie_header(&params.cookies, url);
    if !cookie.is_empty() {
        headers.insert(COOKIE, HeaderValue::from_str(&cookie)?);
    }
    if params.auto_referer
        && let Some(referer) = super::build_referer(url)
    {
        headers.insert(REFERER, HeaderValue::from_str(&referer)?);
    }
    // The first custom header of a name replaces the browser's own; the ones
    // after it of the same name are added next to it. A malformed one is
    // named by its place, never by what it holds: it may be a credential.
    let mut replaced = std::collections::HashSet::new();
    for (index, header) in params.custom_headers.iter().enumerate() {
        if let Some((name, value)) = header.split_once(':') {
            let invalid = || format!("Invalid --add-header #{}", index + 1);
            let name = HeaderName::from_bytes(name.trim().as_bytes()).with_context(invalid)?;
            let value = HeaderValue::from_str(value.trim()).with_context(invalid)?;
            if replaced.insert(name.clone()) {
                headers.insert(name, value);
            } else {
                headers.append(name, value);
            }
        }
    }
    let body = params.data.as_ref().map(|data| Bytes::from(data.clone()));
    if body.is_some() && !headers.contains_key(CONTENT_TYPE) {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    let method = match params.method.to_uppercase().as_str() {
        "POST" => Method::POST,
        "PUT" => Method::PUT,
        "PATCH" => Method::PATCH,
        "DELETE" => Method::DELETE,
        "HEAD" => Method::HEAD,
        _ => Method::GET,
    };
    let options = SafeRequestOptions {
        method,
        headers,
        body,
        config: SafeFetchConfig {
            // `--no-redirect` returns the 3xx as it is.
            max_redirects: if params.no_redirect { 0 } else { MAX_REDIRECTS },
            prefer_markdown: false,
            ..SafeFetchConfig::default()
        },
        ssrf_policy: params.ssrf_policy.clone(),
    };
    Ok((client, options))
}

/// The JSON entry for a response that came back. The conversion's notices go to
/// stderr, labelled with the entry's number, never into the entry.
async fn response_entry(
    response: SafeFetchResponse,
    url: &str,
    index: usize,
    params: &BatchRequestParams,
    start: Instant,
) -> serde_json::Value {
    // An article that a redirect led to is as empty as one asked for by name;
    // a raw-HTML or HEAD run is left as sent.
    if let Some(refusal) = article_refusal(params, url, response.url.as_str()) {
        return serde_json::json!({"url": url, "error": refusal});
    }
    let elapsed = start.elapsed();
    let status = response.status.as_u16();
    // A header value that was not text arrives as the `<binary>` placeholder:
    // that is no media type.
    let content_type = response
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.as_str())
        .filter(|value| *value != "<binary>")
        .unwrap_or("text/html")
        .to_string();

    // Said in the entry, so a prefix is never taken for the whole page: the
    // cap note also names a 206 that holds only part of it.
    let note = response.cap_note();
    let truncated = response.truncated;
    let body_bytes = response.body;
    let body_len = body_bytes.len();

    // The conversion and the title parse are CPU work, a full parse of the body
    // each: they run on the blocking pool, under the entry's own permit, so a
    // slow page cannot hold an async worker that the other entries need
    // (MIK-11458). Like the single fetch, the batch waits for the answer; no
    // deadline is added here, because a timed-out blocking job would keep
    // running after the entry freed its permit. The page's own text, decoded by
    // its charset, is the answer for --raw-html and the fallback when the
    // conversion fails; decoding is a full pass too, so it runs in the job, and
    // only when it is needed (MIK-11453).
    let raw_html = params.raw_html;
    let router = ContentRouter::with_html_options(params.html_options);
    let job_bytes = body_bytes.clone();
    let job_type = content_type.clone();
    let job_url = url.to_string();
    let worked = tokio::task::spawn_blocking(move || {
        let converted =
            (!raw_html).then(|| router.convert_with_url(&job_bytes, &job_type, Some(&job_url)));
        let (markdown, notices) = match converted {
            Some(Ok(result)) => (result.markdown, result.notices),
            _ => (
                nab::content::charset::decode_body(&job_bytes, &job_type).into_owned(),
                Vec::new(),
            ),
        };
        (
            markdown,
            extract_title_from_bytes(&job_bytes, &job_type),
            notices,
        )
    })
    .await;
    let (markdown, title, notices) = match worked {
        Ok(done) => done,
        Err(e) => {
            return serde_json::json!({"url": url, "error": format!("conversion failed: {e}")});
        }
    };
    let markdown = match nab::security::guard_fetch_output(&markdown, "cli_fetch_batch", url) {
        Ok(markdown) => markdown,
        Err(e) => return serde_json::json!({"url": url, "error": e.to_string()}),
    };
    // Entries run side by side on one stderr, so each warning line carries the
    // entry's number; the lines never enter the entry (stdout is the data).
    let labelled: Vec<String> = notices
        .iter()
        .map(|notice| format!("entry {index}: {notice}"))
        .collect();
    for line in super::notice_lines(&labelled) {
        diag!("{line}");
    }
    let budgeted = super::apply_token_budget(&markdown, params.max_output_tokens);
    super::report_cut(&budgeted, Some(url));
    let budget_cut = budgeted
        .truncated
        .then_some((budgeted.shown_tokens, budgeted.total_tokens));
    let markdown = budgeted.markdown;

    let metadata = serde_json::json!({
        "title": title,
        "content_length": body_len,
        "content_type": content_type,
    });

    let mut entry = serde_json::json!({
        "url": url,
        "status": status,
        "content_type": content_type,
        "markdown": markdown,
        "metadata": metadata,
        "elapsed_ms": (elapsed.as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
    });
    if truncated {
        entry["truncated"] = true.into();
    }
    // The token budget cut the page; `truncated` above is the download cap.
    if let Some((shown, total)) = budget_cut {
        entry["shown_tokens"] = shown.into();
        entry["full_tokens"] = total.into();
    }
    if let Some(note) = note {
        entry["note"] = note.into();
    }
    entry
}

/// A batch entry for a URL robots.txt kept from being requested. `target` is
/// the URL that was refused: the entry's own, or a redirect's.
fn skipped_entry(url: &str, target: &str, reason: Reason) -> serde_json::Value {
    let skipped = reason.label();
    let mut entry = serde_json::json!({"url": url, "status": null, "skipped": skipped});
    if target != url {
        entry["target"] = target.into();
    }
    entry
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

/// Extract `<title>` from raw HTML bytes.
fn extract_title_from_bytes(bytes: &bytes::Bytes, content_type: &str) -> Option<String> {
    let html = nab::content::charset::decode_body(bytes, content_type);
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
            if let Some(note) = r.get("note").and_then(|n| n.as_str()) {
                outln!("   {note}");
            }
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
            if let Some(note) = r.get("note").and_then(|n| n.as_str()) {
                outln!("   {note}");
            }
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

    /// One entry through a fresh gate (no pacing, nothing cached).
    async fn entry_for(url: String, params: &BatchRequestParams) -> serde_json::Value {
        let gate = Gate {
            semaphore: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            limiter: std::sync::Arc::new(DomainRateLimiter::new(Duration::ZERO)),
            robots: RobotsCache::new(Duration::ZERO, Duration::ZERO),
        };
        fetch_one_batch_url(url, 1, params, &gate).await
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

    fn page_response(truncated: bool) -> SafeFetchResponse {
        SafeFetchResponse {
            status: reqwest::StatusCode::OK,
            version: reqwest::Version::HTTP_11,
            url: "http://page.test/".parse().expect("url"),
            content_type: "text/html".to_owned(),
            headers: vec![("content-type".to_owned(), "text/html".to_owned())],
            body: Bytes::from_static(b"<html><body><p>kept</p></body></html>"),
            truncated,
            redirect_count: 0,
        }
    }

    #[tokio::test]
    async fn a_content_type_that_was_not_text_is_not_reported_as_a_media_type() {
        let mut response = page_response(false);
        response.headers = vec![("content-type".to_owned(), "<binary>".to_owned())];
        let entry =
            response_entry(response, "http://page.test/", 1, &params(), Instant::now()).await;
        assert_eq!(entry["content_type"], "text/html", "{entry}");
    }

    #[tokio::test]
    async fn a_body_cut_at_the_cap_is_reported_as_cut() {
        let entry = response_entry(
            page_response(true),
            "http://page.test/",
            1,
            &params(),
            Instant::now(),
        )
        .await;
        assert_eq!(entry["truncated"], true, "{entry}");
        let note = entry["note"].as_str().expect("the entry carries a note");
        assert!(note.contains("TRUNCATED"), "{note}");

        let whole = response_entry(
            page_response(false),
            "http://page.test/",
            1,
            &params(),
            Instant::now(),
        )
        .await;
        assert!(whole.get("truncated").is_none(), "{whole}");
        assert!(whole.get("note").is_none(), "{whole}");
    }

    /// MIK-11458: converting one entry's body must not hold the async worker.
    /// The runtime has one worker and one blocking slot. The slot is taken by
    /// a job that waits for a sign from a ticker task, and the ticker only
    /// needs a free worker (it yields, it does not sleep). The entry for a
    /// large page is converted in a task of its own, so it runs on that one
    /// worker, and the counter is read the moment `response_entry` returns.
    /// A conversion with no await point in its path (the code before
    /// MIK-11458) never lets the ticker be polled, so the counter is exactly
    /// 0, on any machine and at any speed. A conversion on the blocking pool
    /// cannot even start before the ticker has run (its slot is taken until
    /// then), so the counter is above 0 whatever the speed. The test does not
    /// ask how long anything took.
    #[test]
    fn a_slow_conversion_does_not_stop_the_other_tasks() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, mpsc};

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .build()
            .expect("a runtime");
        let (release, gate) = mpsc::channel::<()>();
        let ticks = Arc::new(AtomicUsize::new(0));
        let seen = runtime.block_on(async move {
            // Ends when the ticker signals, or when the ticker is gone.
            let hold = tokio::task::spawn_blocking(move || {
                let _ = gate.recv();
            });
            let ticks_for_entry = Arc::clone(&ticks);
            let seen = tokio::spawn(async move {
                let ticks_for_ticker = Arc::clone(&ticks_for_entry);
                let ticker = tokio::spawn(async move {
                    loop {
                        ticks_for_ticker.fetch_add(1, Ordering::SeqCst);
                        let _ = release.send(());
                        tokio::task::yield_now().await;
                    }
                });
                let mut response = page_response(false);
                let page = "<p>one more paragraph of ordinary page text</p>".repeat(3000);
                response.body = Bytes::from(format!("<html><body>{page}</body></html>"));
                let entry =
                    response_entry(response, "http://page.test/", 1, &params(), Instant::now())
                        .await;
                let seen = ticks_for_entry.load(Ordering::SeqCst);
                ticker.abort();
                assert_eq!(entry["status"], 200, "{entry}");
                seen
            })
            .await
            .expect("the entry task finished");
            let _ = hold.await;
            seen
        });
        assert!(
            seen > 0,
            "the conversion held the only worker: the other task never ran"
        );
    }

    #[tokio::test]
    async fn a_malformed_header_is_named_by_position_never_by_value() {
        for header in ["Bad Name: topsecret", "X-Key: topsecret\u{7f}"] {
            let mut bad = params();
            bad.custom_headers = vec!["X-Ok: 1".to_owned(), header.to_owned()];
            let error = prepare("http://93.184.216.34/", &bad)
                .await
                .err()
                .expect("a malformed header is refused");
            let text = format!("{error:#}");
            assert!(!text.contains("topsecret"), "{text}");
            assert!(text.contains("#2"), "{text}");
        }
    }

    #[tokio::test]
    async fn repeated_custom_headers_all_go_and_a_browser_header_is_replaced() {
        let mut many = params();
        many.custom_headers = vec![
            "X-Tag: a".to_owned(),
            "X-Tag: b".to_owned(),
            "User-Agent: mine".to_owned(),
        ];
        let (_client, options) = prepare("http://93.184.216.34/", &many)
            .await
            .expect("prepared");
        let values = |name: &str| -> Vec<String> {
            options
                .headers
                .get_all(name)
                .iter()
                .map(|value| value.to_str().expect("text").to_owned())
                .collect()
        };
        assert_eq!(values("x-tag"), ["a", "b"]);
        assert_eq!(values("user-agent"), ["mine"]);
    }
}
