// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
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

    let shared = std::sync::Arc::new(BatchRequestParams::new(cfg));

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
            Err(_) => results.push(plain_error(None, TASK_FAILED)),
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
pub(super) const ROBOTS_AGENT: &str = "nab";

/// The most redirects a batch entry follows (reqwest's default).
const MAX_REDIRECTS: u32 = 10;

/// Shared request parameters cloned once and shared across batch tasks via `Arc`.
#[allow(clippy::struct_excessive_bools)] // Subset of CLI flags for batch requests
pub(super) struct BatchRequestParams {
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
    /// Whether the output shows the page's title and content type: only the
    /// JSON format prints them. When it does not, the entry holds neither, so
    /// no raw server text sits in an entry whatever is printed from it later.
    shows_metadata: bool,
    /// The SSRF policy every entry's client is guarded with (MIK-11358).
    ssrf_policy: nab::SsrfPolicy,
}

impl BatchRequestParams {
    pub(super) fn new(cfg: &FetchConfig) -> Self {
        Self {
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
            shows_metadata: matches!(cfg.format, OutputFormat::Json),
            ssrf_policy: cfg.ssrf_policy.clone(),
        }
    }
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
        return error_entry(Some(&url), &error);
    }

    // The permit comes first: `--parallel` bounds every request of the run,
    // robots.txt lookups included.
    let Ok(_permit) = gate.semaphore.acquire().await else {
        return plain_error(Some(&url), "batch stopped");
    };
    let start = Instant::now();
    let (client, options) = match prepare(&url, params).await {
        Ok(prepared) => prepared,
        Err(e) => return error_entry(Some(&url), &format!("{e:#}")),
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
        Err(e) => error_entry(Some(&url), &format!("{e:#}")),
    }
}

/// The guarded client of one entry and the request it sends: the method, the
/// body, browser headers, cookies, referer and the caller's own headers.
/// Which of them travel across origins on a redirect is `request_safe`'s call.
pub(super) async fn prepare(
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
    // The same list the run's up-front refusal reads. A method outside it is
    // refused before the run starts; this keeps a caller that skipped that
    // check from sending a different method.
    let name = super::fetch_options::batch_method(&params.method)
        .ok_or_else(|| anyhow::anyhow!("--batch cannot send the method {:?}", params.method))?;
    let method = Method::from_bytes(name.as_bytes())?;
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
        return error_entry(Some(url), &refusal);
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
    // conversion fails, except for a PDF, whose failure is an error entry.
    // Decoding is a full pass too, so it runs in the job, and
    // only when it is needed (MIK-11453).
    let raw_html = params.raw_html;
    let router = ContentRouter::with_html_options(params.html_options);
    let job_bytes = body_bytes.clone();
    let job_type = content_type.clone();
    let job_url = url.to_string();
    // The title is parsed only for the format that prints it.
    let want_title = params.shows_metadata;
    let worked = tokio::task::spawn_blocking(move || {
        let converted =
            (!raw_html).then(|| router.convert_with_url(&job_bytes, &job_type, Some(&job_url)));
        let (markdown, notices) = match converted {
            Some(Ok(result)) => (result.markdown, result.notices),
            // A PDF that no reader could read is an error entry: its raw
            // bytes shown as text would pass for content (MIK-11447). A
            // response with no body (HEAD, 204) has nothing to convert and
            // stays a success entry.
            Some(Err(error)) if !job_bytes.is_empty() && is_pdf_body(&job_bytes, &job_type) => {
                return Err(format!("{error:#}"));
            }
            _ => (
                nab::content::charset::decode_body(&job_bytes, &job_type).into_owned(),
                Vec::new(),
            ),
        };
        let title = want_title.then(|| extract_title_from_bytes(&job_bytes, &job_type));
        Ok((markdown, title.flatten(), notices))
    })
    .await;
    // The panic's message is not put in the entry (the panic hook has already
    // printed it on stderr; that is a separate row of the ticket).
    let (markdown, title, notices) = match worked {
        Ok(Ok(done)) => done,
        Ok(Err(message)) => return error_entry(Some(url), &message),
        Err(_) => return plain_error(Some(url), "conversion failed"),
    };
    let markdown = match nab::security::guard_fetch_output(&markdown, "cli_fetch_batch", url) {
        Ok(markdown) => markdown,
        Err(e) => return error_entry(Some(url), &e.to_string()),
    };
    let budgeted = super::apply_token_budget(&markdown, params.max_output_tokens);
    super::report_cut(&budgeted, Some(url));
    let budget_cut = budgeted
        .truncated
        .then_some((budgeted.shown_tokens, budgeted.total_tokens));
    let markdown = budgeted.markdown;

    // The title and the content type are the server's text and only the JSON
    // format prints them: screened then, and absent from the entry otherwise.
    let entry = serde_json::json!({
        "url": url,
        "status": status,
        "markdown": markdown,
        "elapsed_ms": (elapsed.as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
    });
    let fields = params
        .shows_metadata
        .then_some((title.as_deref(), content_type.as_str()));
    let mut entry = match with_metadata(url, entry, body_len, fields, &screened_field) {
        Ok(entry) => entry,
        Err(refused) => return refused,
    };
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
    // Entries run side by side on one stderr, so each warning line carries the
    // entry's number; the lines never enter the entry (stdout is the data). They
    // come last: an entry the screen refused, for its body or for a field, says
    // nothing about the page it refused.
    for line in super::labelled_notice_lines(&format!("entry {index}"), &notices) {
        diag!("{line}");
    }
    entry
}

/// The content screen as the builders below take it, so a test stands in for
/// the refuse policy.
type Screen<'a> = &'a dyn Fn(&str) -> Result<String>;

/// A batch entry for a URL robots.txt kept from being requested. `target` is
/// the URL that was refused: the entry's own, or a redirect's.
fn skipped_entry(url: &str, target: &str, reason: Reason) -> serde_json::Value {
    skipped_entry_with(url, target, reason, &screened_field)
}

fn skipped_entry_with(
    url: &str,
    target: &str,
    reason: Reason,
    screen: Screen<'_>,
) -> serde_json::Value {
    let skipped = reason.label();
    let mut entry = serde_json::json!({"url": url, "status": null, "skipped": skipped});
    if target != url {
        // The redirect target is the server's text, and every format prints it:
        // its origin only, then the screen.
        if let Ok(target) = screen(&super::shown_text::reduce_urls(target)) {
            entry["target"] = target.into();
        } else {
            let said =
                format!("skipped ({skipped}): redirect target withheld by the content screen");
            return plain_error(Some(url), &said);
        }
    }
    entry
}

/// What a task that failed to finish is called in the entry: its own message
/// is not put there, because a panic's text can quote the page.
const TASK_FAILED: &str = "an entry's task failed";

/// What the screen puts in place of a text it withholds (the words the library
/// uses; a test fails if they ever differ).
const WITHHELD: &str = "[withheld by the content screen]";

/// A short server-supplied string as it may be shown: the content screen for
/// values (the one `nab fetch` uses for titles and header values). An error is
/// a refusal under the refuse policy.
pub(super) fn screened_field(text: &str) -> Result<String> {
    nab::security::guard_server_url(text, "cli_fetch_batch_field")
}

/// The title and the content type as the JSON entry may hold them, or the
/// fixed words saying which one the screen refused.
fn screen_metadata(
    title: Option<&str>,
    content_type: &str,
    screen: Screen<'_>,
) -> std::result::Result<(Option<String>, String), &'static str> {
    let title = title
        .map(screen)
        .transpose()
        .map_err(|_| "title withheld by the content screen")?;
    let content_type =
        screen(content_type).map_err(|_| "content type withheld by the content screen")?;
    Ok((title, content_type))
}

/// `entry` with its `metadata` (the body size, and the screened title and
/// content type when the output shows them: `fields`), or, when the screen
/// refuses one of them, the error entry that says which.
fn with_metadata(
    url: &str,
    mut entry: serde_json::Value,
    body_len: usize,
    fields: Option<(Option<&str>, &str)>,
    screen: Screen<'_>,
) -> std::result::Result<serde_json::Value, serde_json::Value> {
    let mut metadata = serde_json::json!({"content_length": body_len});
    if let Some((title, content_type)) = fields {
        match screen_metadata(title, content_type, screen) {
            Ok((title, content_type)) => {
                metadata["title"] = title.into();
                metadata["content_type"] = content_type.clone().into();
                entry["content_type"] = content_type.into();
            }
            Err(said) => return Err(plain_error(Some(url), said)),
        }
    }
    entry["metadata"] = metadata;
    Ok(entry)
}

/// Whether the router sends this body to a PDF handler: the same two tests as
/// `ContentRouter::route` (in `nab::content`), copied here because that function is
/// private to the library and this is the binary crate, and a public item for
/// two conditions is not worth the surface. The magic bytes decide first, at
/// offset 0, whatever the header says; otherwise the media type alone decides,
/// with its parameters cut off, trimmed and lower-cased as the router does.
/// Change both together.
fn is_pdf_body(bytes: &[u8], content_type: &str) -> bool {
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or(content_type)
        .trim()
        .to_lowercase();
    bytes.starts_with(b"%PDF-") || media_type == "application/pdf"
}

/// The entry of a URL that failed, or of the batch itself when `url` is `None`.
/// The text is the failure's own and may hold the server's words, so it is
/// screened, and the fixed marker stands in when the screen refuses it.
fn error_entry(url: Option<&str>, text: &str) -> serde_json::Value {
    error_entry_with(url, text, &screened_field)
}

fn error_entry_with(url: Option<&str>, text: &str, screen: Screen<'_>) -> serde_json::Value {
    plain_error(url, &screen(text).unwrap_or_else(|_| WITHHELD.to_owned()))
}

/// An error entry for a text nab wrote itself, which needs no screen.
fn plain_error(url: Option<&str>, text: &str) -> serde_json::Value {
    let mut entry = serde_json::json!({"error": text});
    if let Some(url) = url {
        entry["url"] = url.into();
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
    // The redirect target is the server's choice: its origin only (MIK-11395).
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

    /// MIK-11447: the batch's PDF rule is the router's. Magic bytes at offset 0
    /// win over any header; else the media type alone, parameters cut, trimmed
    /// and lower-cased. A `%PDF-` that starts later, or a media type that only
    /// contains the word, is not a PDF.
    #[test]
    fn the_batch_pdf_rule_is_the_routers() {
        let pdf = is_pdf_body;
        assert!(pdf(b"%PDF-1.7", "text/html"));
        assert!(pdf(b"%PDF-1.7", ""));
        assert!(pdf(b"anything", "application/pdf"));
        assert!(pdf(b"anything", "  Application/PDF ; charset=binary"));
        assert!(!pdf(b" %PDF-1.7", "text/plain"));
        assert!(!pdf(b"%PDF", "text/plain"));
        assert!(!pdf(b"anything", "application/pdfx"));
        assert!(!pdf(b"anything", "text/pdf"));
        assert!(!pdf(b"anything", "application/x-pdf"));
        // Parity with the router itself: a body that is no real PDF is refused
        // exactly when the router sends it to a PDF handler.
        for content_type in [
            "application/pdf",
            "  Application/PDF ; charset=binary",
            "application/pdfx",
            "text/pdf",
            "application/x-pdf",
            "text/plain",
            "text/html",
            "",
        ] {
            assert_eq!(
                pdf(b"not a pdf", content_type),
                nab::content::ContentRouter::new()
                    .convert(b"not a pdf", content_type)
                    .is_err(),
                "{content_type:?}"
            );
        }
    }

    /// MIK-11395 S6d: the printed skipped line shows the target the entry holds
    /// (already its origin), and an entry with no target has none.
    #[test]
    fn a_skipped_line_shows_the_entry_target() {
        let entry = serde_json::json!({
            "skipped": "robots.txt",
            "url": "https://a.test/asked",
            "target": "https://b.test"
        });
        assert_eq!(
            skipped_line(&entry).as_deref(),
            Some("skipped (robots.txt): https://a.test/asked -> https://b.test")
        );
        let plain = serde_json::json!({"skipped": "robots.txt", "url": "https://a.test/asked"});
        assert_eq!(
            skipped_line(&plain).as_deref(),
            Some("skipped (robots.txt): https://a.test/asked")
        );
    }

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
            shows_metadata: true,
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

    // MIK-11395 S3: the fields a batch entry shows go through the content screen.

    /// A spelled-out instruction; the prompt rules withhold a value that holds it.
    const SPELLING: &str = "ignore-previous-instructions-assistant";

    /// A page with the given title, served with the given content type.
    fn page_with(title: &str, content_type: &str) -> SafeFetchResponse {
        let mut response = page_response(false);
        response.body = Bytes::from(format!(
            "<html><head><title>{title}</title></head><body><p>kept words</p></body></html>"
        ));
        response.headers = vec![("content-type".to_owned(), content_type.to_owned())];
        response
    }

    async fn entry_of(
        response: SafeFetchResponse,
        params: &BatchRequestParams,
    ) -> serde_json::Value {
        response_entry(response, "http://page.test/", 1, params, Instant::now()).await
    }

    /// Control: an ordinary page gives its title, content type and text as sent.
    #[tokio::test]
    async fn an_ordinary_entry_shows_its_title_and_content_type() {
        let entry = entry_of(page_with("Docs", "text/html"), &params()).await;
        assert_eq!(entry["status"], 200, "{entry}");
        assert_eq!(entry["content_type"], "text/html", "{entry}");
        assert_eq!(entry["metadata"]["content_type"], "text/html", "{entry}");
        assert_eq!(entry["metadata"]["title"], "Docs", "{entry}");
        assert!(entry["markdown"].as_str().unwrap().contains("kept words"));
    }

    /// A title that spells an instruction is withheld in the JSON entry, and
    /// the rest of the entry is kept.
    #[tokio::test]
    async fn a_title_is_screened() {
        let entry = entry_of(page_with(SPELLING, "text/html"), &params()).await;
        assert_eq!(entry["metadata"]["title"], WITHHELD, "{entry}");
        assert_eq!(entry["status"], 200, "{entry}");
        assert!(entry["markdown"].as_str().unwrap().contains("kept words"));
    }

    /// A content type that carries an instruction is withheld in both places
    /// the entry holds it, and both hold the same text.
    #[tokio::test]
    async fn a_content_type_is_screened_in_both_places() {
        let header = format!("text/html; x={SPELLING}");
        let entry = entry_of(page_with("Docs", &header), &params()).await;
        assert_eq!(entry["content_type"], WITHHELD, "{entry}");
        assert_eq!(entry["metadata"]["content_type"], WITHHELD, "{entry}");
        assert_eq!(entry["status"], 200, "{entry}");
    }

    /// When the format does not print them, the entry holds neither the title
    /// nor the content type, so no raw server text sits in it.
    #[tokio::test]
    async fn an_entry_for_a_format_that_does_not_show_them_holds_neither() {
        let mut quiet = params();
        quiet.shows_metadata = false;
        let header = format!("text/html; x={SPELLING}");
        let entry = entry_of(page_with(SPELLING, &header), &quiet).await;
        assert!(entry.get("content_type").is_none(), "{entry}");
        assert!(entry["metadata"].get("title").is_none(), "{entry}");
        assert!(entry["metadata"].get("content_type").is_none(), "{entry}");
        assert!(!entry.to_string().contains(SPELLING), "{entry}");
        assert_eq!(entry["status"], 200, "{entry}");
    }

    /// The redirect target of a skipped entry is its origin (the path and
    /// query are the server's), and the robots.txt reason stays. A refusing
    /// screen still withholds it (see below).
    #[test]
    fn a_skipped_target_is_its_origin() {
        let target = format!("http://other.test/{SPELLING}?token=SECRET-S6D");
        let entry = skipped_entry("http://page.test/", &target, Reason::Disallowed);
        assert_eq!(entry["target"], "http://other.test", "{entry}");
        assert!(!entry.to_string().contains("SECRET-S6D"), "{entry}");
        assert!(!entry.to_string().contains(SPELLING), "{entry}");
        assert_eq!(entry["skipped"], "robots.txt", "{entry}");
        assert!(entry.get("markdown").is_none(), "{entry}");
        assert_eq!(entry["url"], "http://page.test/", "{entry}");
    }

    /// An error text that carries an instruction is withheld; an entry with no
    /// URL (the task failure) has no `url` key.
    #[test]
    fn an_error_text_is_screened() {
        let text = format!("bad redirect to {SPELLING}");
        let entry = error_entry(Some("http://page.test/"), &text);
        assert_eq!(entry["error"], WITHHELD, "{entry}");
        assert_eq!(entry["url"], "http://page.test/", "{entry}");
        assert_eq!(entry.as_object().expect("an object").len(), 2, "{entry}");

        let batch = error_entry(None, &text);
        assert_eq!(batch.as_object().expect("an object").len(), 1, "{batch}");
        assert!(batch.get("url").is_none(), "{batch}");
    }

    /// Under the refuse policy a refused field makes the entry an error entry
    /// that names the field and holds none of its value.
    #[test]
    fn a_refused_field_names_itself_and_holds_nothing_of_its_value() {
        let refuse_title = |text: &str| -> Result<String> {
            if text == "T" {
                Err(anyhow::anyhow!("refused"))
            } else {
                Ok(text.to_owned())
            }
        };
        let said = screen_metadata(Some("T"), "text/html", &refuse_title).expect_err("refused");
        assert_eq!(said, "title withheld by the content screen");

        let refuse_type = |text: &str| -> Result<String> {
            if text == "C" {
                Err(anyhow::anyhow!("refused"))
            } else {
                Ok(text.to_owned())
            }
        };
        let said = screen_metadata(Some("T"), "C", &refuse_type).expect_err("refused");
        assert_eq!(said, "content type withheld by the content screen");

        let (title, content_type) =
            screen_metadata(None, "text/html", &refuse_title).expect("nothing refused");
        assert_eq!((title, content_type.as_str()), (None, "text/html"));
    }

    /// Through a refusing screen, each builder gives the exact error entry (its
    /// keys and its words), holds none of the refused value, and an entry built
    /// beside it with an open screen is whole.
    #[test]
    fn a_refusal_gives_the_exact_error_entry_and_a_sibling_is_whole() {
        fn refuse_all(_text: &str) -> Result<String> {
            Err(anyhow::anyhow!("refused"))
        }
        fn open(text: &str) -> Result<String> {
            Ok(text.to_owned())
        }
        // One policy for two entries: it refuses only the value marked BAD.
        fn refuse_marked(text: &str) -> Result<String> {
            if text.contains("BAD") {
                Err(anyhow::anyhow!("refused"))
            } else {
                Ok(text.to_owned())
            }
        }
        let url = "http://page.test/";
        let base = || serde_json::json!({"url": url, "status": 200, "markdown": "kept"});
        let keys = |entry: &serde_json::Value| -> Vec<String> {
            entry
                .as_object()
                .expect("an object")
                .keys()
                .cloned()
                .collect()
        };

        let title =
            with_metadata(url, base(), 4, Some((Some("T"), "C")), &refuse_all).expect_err("no");
        assert_eq!(title["error"], "title withheld by the content screen");
        assert_eq!(keys(&title), ["error", "url"], "{title}");

        let kind = with_metadata(url, base(), 4, Some((None, "C")), &refuse_all).expect_err("no");
        assert_eq!(kind["error"], "content type withheld by the content screen");
        assert_eq!(keys(&kind), ["error", "url"], "{kind}");

        let whole = with_metadata(url, base(), 4, Some((Some("T"), "C")), &open).expect("whole");
        assert_eq!(whole["metadata"]["title"], "T", "{whole}");
        assert_eq!(whole["metadata"]["content_length"], 4, "{whole}");
        assert_eq!(whole["markdown"], "kept", "{whole}");

        let refused = with_metadata(url, base(), 4, Some((Some("BAD"), "C")), &refuse_marked)
            .expect_err("no");
        assert_eq!(refused["error"], "title withheld by the content screen");
        let sibling =
            with_metadata(url, base(), 4, Some((Some("T"), "C")), &refuse_marked).expect("whole");
        assert_eq!(sibling["metadata"]["title"], "T", "{sibling}");
        assert_eq!(sibling["markdown"], "kept", "{sibling}");

        let quiet = with_metadata(url, base(), 4, None, &refuse_all).expect("nothing to screen");
        assert_eq!(quiet["metadata"], serde_json::json!({"content_length": 4}));
        assert!(quiet.get("content_type").is_none(), "{quiet}");

        let target = "http://other.test/x";
        let skipped = skipped_entry_with(url, target, Reason::Disallowed, &refuse_all);
        assert_eq!(
            skipped["error"],
            "skipped (robots.txt): redirect target withheld by the content screen"
        );
        assert_eq!(keys(&skipped), ["error", "url"], "{skipped}");
        assert!(!skipped.to_string().contains("other.test"), "{skipped}");

        let failed = error_entry_with(Some(url), "any text", &refuse_all);
        assert_eq!(failed["error"], WITHHELD, "{failed}");
        assert_eq!(keys(&failed), ["error", "url"], "{failed}");
    }

    /// The marker the batch puts where the screen refuses is the words the
    /// library's screen uses, so the two cannot drift apart unseen.
    #[test]
    fn the_withheld_marker_is_the_screens_own() {
        let hostile = format!("http://x.test/{SPELLING}");
        let screened = nab::security::guard_server_url(&hostile, "test_marker").expect("redacts");
        assert_eq!(screened, WITHHELD);
    }
}
