// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! HTTP fetch helpers for `nab-mcp` tool implementations.
//!
//! Low-level async helpers used by the tool `run` methods:
//! cookie resolution, safe/cookie-injected fetch, body conversion,
//! response formatting, and validation test runners.

use std::fmt::Write as FmtWrite;
use std::time::Instant;

use reqwest::header::{COOKIE, HeaderValue};
use rust_mcp_sdk::schema::schema_utils::CallToolError;
use url::Url;

use nab::content::ContentRouter;
use nab::content::html::HtmlConversionOptions;
use nab::{AcceleratedClient, SafeFetchConfig, SafeRequestOptions};

// ─── Cookie helpers ───────────────────────────────────────────────────────────

/// What the `cookies` parameter of a tool asks for. The one classification
/// both the browser resolution and a session refresh read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CookieSelector {
    /// Omitted, empty or `auto`: the default browser.
    Default,
    /// `none`: no cookies.
    NoCookies,
    /// A browser the caller named.
    Named(String),
}

impl CookieSelector {
    pub(crate) fn of(browser: Option<&str>) -> Self {
        match browser.map(str::trim).filter(|value| !value.is_empty()) {
            Some(value) if value.eq_ignore_ascii_case("none") => Self::NoCookies,
            Some(value) if value.eq_ignore_ascii_case("auto") => Self::Default,
            Some(value) => Self::Named(value.to_string()),
            None => Self::Default,
        }
    }
}

pub(crate) fn resolve_cookie_browser_name(browser: Option<&str>) -> Option<String> {
    resolve_cookie_browser_name_with(browser, || {
        nab::detect_default_browser().map_or_else(
            |_| "chrome".to_string(),
            |browser| browser.as_str().to_string(),
        )
    })
}

fn resolve_cookie_browser_name_with<F>(browser: Option<&str>, detect_default: F) -> Option<String>
where
    F: FnOnce() -> String,
{
    match CookieSelector::of(browser) {
        CookieSelector::NoCookies => None,
        CookieSelector::Default => Some(detect_default()),
        CookieSelector::Named(value) => Some(value),
    }
}

/// Resolve cookie header for a URL from the requested browser.
pub(crate) fn resolve_cookie_header(url: &str, browser: Option<&str>) -> String {
    let browser = resolve_cookie_browser_name(browser);
    nab::util::resolve_cookie_header_for_url(url, browser.as_deref())
}

// ─── Fetch helpers ────────────────────────────────────────────────────────────

pub(crate) fn validate_tool_url(url: &str) -> Result<Url, CallToolError> {
    let parsed = url
        .parse::<Url>()
        .map_err(|e| CallToolError::from_message(format!("Invalid URL '{url}': {e}")))?;
    nab::validate_url(&parsed).map_err(|e| CallToolError::from_message(e.to_string()))?;
    Ok(parsed)
}

/// One fetched response, as the fetch tools consume it.
pub(crate) struct FetchedPage {
    pub status: reqwest::StatusCode,
    pub content_type: String,
    pub headers: Vec<(String, String)>,
    pub body: bytes::Bytes,
    pub elapsed: std::time::Duration,
    /// Warning that the body is not the whole representation (cut at the
    /// download cap, or a partial 206); the same text goes to the summary and
    /// to `structuredContent`.
    pub download_note: Option<String>,
    /// The URL the response came from, after redirects.
    pub final_url: String,
}

/// An X Article is filled in by the logged-in page, so a response that came
/// from one (a link that only redirects there) is the empty shell, never
/// content: the one answer is the remedy, naming where a redirect landed.
///
/// A copy of `refuse_article_landing` in `src/cmd/mod.rs`: the MCP server and
/// the CLI are separate crates and no public item carries it across. Edit both
/// together.
pub(crate) fn refuse_article_landing(
    requested: &str,
    final_url: &str,
) -> Result<(), CallToolError> {
    if !nab::url_class::is_x_article_url(final_url) {
        return Ok(());
    }
    let remedy = nab::url_class::X_ARTICLE_REMEDY;
    if requested == final_url {
        return Err(CallToolError::from_message(remedy.to_owned()));
    }
    // Where it landed, as origin and article id only: the rest of a
    // server-chosen address (more path, query, fragment) is not for the user's
    // logs.
    let landed = nab::url_class::canonical_x_article_url(final_url)
        .and_then(|canonical| url::Url::parse(&canonical).ok())
        .and_then(|parsed| {
            let id = parsed.path_segments()?.nth(2)?.to_owned();
            Some(format!("https://x.com/i/article/{id}"))
        })
        .unwrap_or_default();
    Err(CallToolError::from_message(format!(
        "{remedy} The link went to {landed}."
    )))
}

/// Fetch via `request_safe` and return the response components.
///
/// Cookies are reused across hops and calls on the named-session path only
/// (the session's twin shares its jar); any other client sends the cookies in
/// the request headers and keeps none between hops.
///
/// `ssrf_policy` governs SSRF validation for the request and any redirects.
/// Callers pass [`nab::SsrfPolicy::deny_all`] for the default locked-down path
/// or a relaxed policy when the per-call private-IP opt-out is enabled.
pub(crate) async fn fetch_safe_response(
    client: &AcceleratedClient,
    url: &str,
    config: &SafeFetchConfig,
    ssrf_policy: &nab::SsrfPolicy,
    start: Instant,
) -> Result<FetchedPage, CallToolError> {
    let safe_resp = client
        .request_safe(
            url,
            SafeRequestOptions {
                config: config.clone(),
                ssrf_policy: ssrf_policy.clone(),
                ..SafeRequestOptions::default()
            },
        )
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))?;
    let elapsed = start.elapsed();
    let final_url = safe_resp.url.to_string();
    let download_note = safe_resp.cap_note();
    Ok(FetchedPage {
        status: safe_resp.status,
        content_type: safe_resp.content_type,
        headers: safe_resp.headers,
        body: safe_resp.body,
        elapsed,
        download_note,
        final_url,
    })
}

/// Fetch with a cookie header and return the response components.
///
/// `ssrf_policy` governs SSRF validation for the request and any redirects.
pub(crate) async fn fetch_with_cookies(
    client: &AcceleratedClient,
    url: &str,
    cookie_header: &str,
    profile: &nab::fingerprint::BrowserProfile,
    ssrf_policy: &nab::SsrfPolicy,
    start: Instant,
) -> Result<FetchedPage, CallToolError> {
    let mut headers = profile.to_headers();
    if !cookie_header.is_empty() {
        let cookie_value = HeaderValue::from_str(cookie_header)
            .map_err(|e| CallToolError::from_message(e.to_string()))?;
        headers.insert(COOKIE, cookie_value);
    }

    let safe_resp = client
        .request_safe(
            url,
            SafeRequestOptions {
                headers,
                config: SafeFetchConfig::default(),
                ssrf_policy: ssrf_policy.clone(),
                ..SafeRequestOptions::default()
            },
        )
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))?;
    let elapsed = start.elapsed();
    let final_url = safe_resp.url.to_string();
    let download_note = safe_resp.cap_note();
    Ok(FetchedPage {
        status: safe_resp.status,
        content_type: safe_resp.content_type,
        headers: safe_resp.headers,
        body: safe_resp.body,
        elapsed,
        download_note,
        final_url,
    })
}

/// Fetch with `browser`'s cookies, each judged at every hop of the chain
/// ([`AcceleratedClient::request_safe_with_browser_cookies`]), and return the
/// response components.
///
/// `ssrf_policy` governs SSRF validation for the request and any redirects.
pub(crate) async fn fetch_with_browser_cookies(
    client: &AcceleratedClient,
    url: &str,
    browser: &str,
    profile: &nab::fingerprint::BrowserProfile,
    ssrf_policy: &nab::SsrfPolicy,
    start: Instant,
) -> Result<FetchedPage, CallToolError> {
    let safe_resp = client
        .request_safe_with_browser_cookies(
            url,
            SafeRequestOptions {
                headers: profile.to_headers(),
                config: SafeFetchConfig::default(),
                ssrf_policy: ssrf_policy.clone(),
                ..SafeRequestOptions::default()
            },
            browser,
        )
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))?;
    let elapsed = start.elapsed();
    let final_url = safe_resp.url.to_string();
    let download_note = safe_resp.cap_note();
    Ok(FetchedPage {
        status: safe_resp.status,
        content_type: safe_resp.content_type,
        headers: safe_resp.headers,
        body: safe_resp.body,
        elapsed,
        download_note,
        final_url,
    })
}

/// Fetch a URL on a named session's client (see
/// [`AcceleratedClient::from_session`]), whose cookie store holds the
/// session's cookies, under `policy`: the environment's policy plus the
/// call's own private-address allowance, for this call only.
///
/// The URL is vetted once, inside `request_safe`, under `policy` and before
/// anything is sent; the tool has no earlier check that repeats it. Every hop
/// gets the approved address as its connection target, on direct connections
/// only: an environment proxy resolves the host itself, so the hop is
/// approved but not pinned. The body size is capped.
pub(crate) async fn fetch_with_session_response(
    session_client: &AcceleratedClient,
    url: &str,
    policy: &nab::SsrfPolicy,
    start: Instant,
) -> Result<FetchedPage, CallToolError> {
    fetch_safe_response(
        session_client,
        url,
        &SafeFetchConfig::default(),
        policy,
        start,
    )
    .await
}

/// Convert body bytes to markdown asynchronously via `spawn_blocking`.
pub(crate) async fn convert_body_async(
    body_bytes: &bytes::Bytes,
    content_type: &str,
    url: &str,
) -> Result<nab::content::ConversionResult, CallToolError> {
    convert_body_async_with_options(
        body_bytes,
        content_type,
        url,
        HtmlConversionOptions::default(),
    )
    .await
}

/// Convert body bytes to markdown asynchronously with explicit HTML options.
pub(crate) async fn convert_body_async_with_options(
    body_bytes: &bytes::Bytes,
    content_type: &str,
    url: &str,
    html_options: HtmlConversionOptions,
) -> Result<nab::content::ConversionResult, CallToolError> {
    let bytes_clone = body_bytes.to_vec();
    let ct_clone = content_type.to_string();
    let url_clone = url.to_string();
    let router = ContentRouter::with_html_options(html_options);
    let may_prepare = cfg!(target_os = "macos") && body_bytes.starts_with(b"%PDF-");
    let conversion = tokio::task::spawn_blocking(move || {
        router.convert_with_url(&bytes_clone, &ct_clone, Some(&url_clone))
    });
    let converted = if may_prepare {
        before_the_client_gives_up(conversion, PDF_LIMIT).await?
    } else {
        conversion.await
    };
    converted
        .map_err(|e| CallToolError::from_message(e.to_string()))?
        .map_err(|e| CallToolError::from_message(e.to_string()))
}

/// Many MCP clients give up on a call after 60 s, and then show no reason. The
/// rest is for the download. Only a scanned PDF for which macOS first has to
/// prepare its text recognition normally takes this long.
const PDF_LIMIT: std::time::Duration = std::time::Duration::from_secs(45);

/// The outcome of `conversion`, or after `limit` an error that says to call
/// again. The conversion is not stopped, so the preparation goes on in this
/// server and the next call finds it done.
async fn before_the_client_gives_up<T>(
    conversion: tokio::task::JoinHandle<T>,
    limit: std::time::Duration,
) -> Result<Result<T, tokio::task::JoinError>, CallToolError> {
    tokio::time::timeout(limit, conversion).await.map_err(|_| {
        CallToolError::from_message(format!(
            "The PDF was not read within {} s. If it is a scan, macOS is preparing its text \
             recognition for the first one after nab was installed or updated. That goes on in \
             the background and can take two minutes: fetch the PDF again then.",
            limit.as_secs()
        ))
    })
}

/// Attempt to recover article content from Next.js content chunks.
///
/// Called when the initial extraction yields thin content on a Next.js page
/// with `__NEXT_DATA__` containing only metadata.  Makes up to 3 secondary
/// HTTP requests: webpack runtime, page component, and content chunk.
///
/// Returns `Some(markdown)` on success, `None` if recovery fails.
pub(crate) async fn recover_nextjs_chunks(
    client: &AcceleratedClient,
    html: &str,
    page_url: &str,
) -> Option<String> {
    nab::util::recover_nextjs_chunks(client, html, page_url).await
}

// ─── Output formatting helpers ────────────────────────────────────────────────

/// Write the response status/timing/header summary to `output`. Header values
/// are the server's own text, so each goes through the content screen; one the
/// refuse policy refuses fails the call.
pub(crate) fn write_response_summary(
    output: &mut String,
    status: reqwest::StatusCode,
    elapsed: std::time::Duration,
    show_headers: bool,
    response_headers: &[(String, String)],
) -> Result<(), CallToolError> {
    output.push_str("\n📊 Response:\n");
    let _ = writeln!(output, "   Status: {status}");
    let _ = writeln!(output, "   Time: {:.2}ms", elapsed.as_secs_f64() * 1000.0);

    if show_headers {
        output.push_str("\n📋 Headers:\n");
        for (name, value) in response_headers {
            // The name is the server's text as well, screened like the value
            // (the CLI does the same with the same function).
            let name = nab::security::guard_server_url(name, "mcp_header_name")
                .map_err(|e| CallToolError::from_message(e.to_string()))?;
            let value = nab::security::guard_server_url(value, "mcp_header")
                .map_err(|e| CallToolError::from_message(e.to_string()))?;
            let _ = writeln!(output, "   {name}: {value}");
        }
    }
    Ok(())
}

/// Write the body size line to `output`, plus the download-cap warning when
/// there is one. The same note goes into the structured result, so a caller
/// derives it once per response.
pub(crate) fn write_body_info(output: &mut String, body_len: usize, download_note: Option<&str>) {
    let _ = writeln!(output, "\n📄 Body: {body_len} bytes");
    if let Some(note) = download_note {
        let _ = writeln!(output, "⚠️ {note}");
    }
}

// ─── Validation test runners ─────────────────────────────────────────────────

/// Run a simple fetch-and-check validation test.
pub(crate) async fn run_validation_test(
    client: &AcceleratedClient,
    output: &mut String,
    label: &str,
    url: &str,
    expected_keyword: &str,
) {
    output.push_str(label);
    // Its only caller (`ValidateTool`, which takes no arguments) passes
    // addresses written in that tool's own source, never one a client or a page
    // names, so the plain call is enough.
    let test_start = Instant::now();
    match client.fetch_text(url).await {
        Ok(body) => {
            if body.contains(expected_keyword) {
                let _ = writeln!(
                    output,
                    "✅ {:.0}ms, {} bytes",
                    test_start.elapsed().as_secs_f64() * 1000.0,
                    body.len()
                );
            } else {
                output.push_str("⚠️ Unexpected content\n");
            }
        }
        Err(e) => {
            let _ = writeln!(output, "❌ {}", crate::shown_message(&e.to_string()));
        }
    }
}

/// Run the TLS 1.3 validation test.
pub(crate) async fn run_tls_test(client: &AcceleratedClient, output: &mut String) {
    run_tls_test_at(client, output, "https://www.cloudflare.com").await;
}

/// [`run_tls_test`] against `url` (a test passes one that fails).
async fn run_tls_test_at(client: &AcceleratedClient, output: &mut String, url: &str) {
    output.push_str("3️⃣  TLS 1.3 (cloudflare.com)... ");
    let test_start = Instant::now();
    match client.fetch(url).await {
        Ok(response) => {
            if response.status().is_success() {
                let _ = writeln!(
                    output,
                    "✅ {:.0}ms",
                    test_start.elapsed().as_secs_f64() * 1000.0
                );
            } else {
                let _ = writeln!(output, "⚠️ Status: {}", response.status());
            }
        }
        Err(e) => {
            let _ = writeln!(output, "❌ {}", crate::shown_message(&e.to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CookieSelector, before_the_client_gives_up, resolve_cookie_browser_name_with,
        run_tls_test_at, run_validation_test, write_body_info,
    };

    /// MIK-12023 SCAN.3: a call answers in time, says to call again, and
    /// leaves the work running for the next call.
    #[tokio::test]
    async fn a_pdf_that_takes_too_long_is_answered_and_goes_on() {
        let (done, finished) = std::sync::mpsc::channel();
        let slow = tokio::task::spawn_blocking(move || {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let _ = done.send(());
        });
        let error = before_the_client_gives_up(slow, std::time::Duration::from_millis(20))
            .await
            .expect_err("over the limit");
        assert!(error.to_string().contains("fetch the PDF again"), "{error}");
        finished
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the work went on");

        let quick = tokio::task::spawn_blocking(|| 7);
        let read = before_the_client_gives_up(quick, std::time::Duration::from_secs(30)).await;
        assert_eq!(read.expect("in time").expect("no panic"), 7);
    }

    /// MIK-11395 F1: both validation runners print a failed request's error
    /// through the shared reduction. The URL names a closed local port with a
    /// token in its path, so the request fails and its error quotes the URL;
    /// the sentinel is first proven to be in the raw error.
    #[tokio::test]
    async fn the_validation_runners_print_no_url_path_of_a_failed_request() {
        // A local port that was free a moment ago and has no listener now.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("a free port")
            .local_addr()
            .expect("its address")
            .port();
        let origin = format!("http://127.0.0.1:{port}");
        let url = format!("{origin}/p/SECRET-F1?token=SECRET-F1");
        let url = url.as_str();
        let client = nab::AcceleratedClient::new_http1_only().expect("client");
        let raw = client
            .fetch(url)
            .await
            .expect_err("nothing listens on port 1");
        assert!(raw.to_string().contains("SECRET-F1"), "{raw}");

        let mut basic = String::new();
        run_validation_test(&client, &mut basic, "label... ", url, "keyword").await;
        let mut tls = String::new();
        run_tls_test_at(&client, &mut tls, url).await;
        for (name, said) in [("basic", basic), ("tls", tls)] {
            assert!(
                said.contains('❌'),
                "{name}: the request did not fail: {said}"
            );
            assert!(!said.contains("SECRET-F1"), "{name}: {said}");
            assert!(said.contains(&origin), "{name}: {said}");
        }
    }

    #[test]
    fn body_info_warns_only_when_the_cap_cut_the_body() {
        let mut whole = String::new();
        write_body_info(&mut whole, 100, None);
        assert!(!whole.contains("TRUNCATED"), "{whole}");

        let note = nab::http_client::truncation_note(100);
        let mut cut = String::new();
        write_body_info(&mut cut, 100, Some(&note));
        assert!(cut.contains("TRUNCATED"), "{cut}");
    }

    #[test]
    fn cookie_browser_defaults_to_auto_detection_when_omitted() {
        let browser = resolve_cookie_browser_name_with(None, || "firefox".to_string());
        assert_eq!(browser.as_deref(), Some("firefox"));
    }

    #[test]
    fn cookie_browser_auto_uses_detected_default() {
        let browser = resolve_cookie_browser_name_with(Some("auto"), || "brave".to_string());
        assert_eq!(browser.as_deref(), Some("brave"));
    }

    #[test]
    fn cookie_browser_none_disables_cookies() {
        let browser = resolve_cookie_browser_name_with(Some("none"), || "chrome".to_string());
        assert_eq!(browser, None);
    }

    #[test]
    fn cookie_browser_preserves_explicit_override() {
        let browser = resolve_cookie_browser_name_with(Some("safari"), || "chrome".to_string());
        assert_eq!(browser.as_deref(), Some("safari"));
    }

    #[test]
    fn the_selector_tells_a_named_browser_from_the_default() {
        for default in [None, Some(""), Some("  "), Some("auto"), Some("AUTO")] {
            assert_eq!(
                CookieSelector::of(default),
                CookieSelector::Default,
                "{default:?}"
            );
        }
        for none in [Some("none"), Some(" None ")] {
            assert_eq!(
                CookieSelector::of(none),
                CookieSelector::NoCookies,
                "{none:?}"
            );
        }
        assert_eq!(
            CookieSelector::of(Some(" Chrome ")),
            CookieSelector::Named("Chrome".to_owned())
        );
        assert_eq!(
            CookieSelector::of(Some("brave")),
            CookieSelector::Named("brave".to_owned())
        );
    }
}
