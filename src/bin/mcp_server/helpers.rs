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

fn resolve_cookie_browser_name(browser: Option<&str>) -> Option<String> {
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
    match browser.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) if value.eq_ignore_ascii_case("none") => None,
        Some(value) if value.eq_ignore_ascii_case("auto") => Some(detect_default()),
        Some(value) => Some(value.to_string()),
        None => Some(detect_default()),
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

pub(crate) async fn read_response_capped(
    response: reqwest::Response,
) -> Result<bytes::Bytes, CallToolError> {
    Ok(read_response_flagged(response).await?.0)
}

/// Like `read_response_capped`, and also says whether the cap cut the body.
async fn read_response_flagged(
    response: reqwest::Response,
) -> Result<(bytes::Bytes, bool), CallToolError> {
    nab::http_client::read_body_capped(response, nab::DEFAULT_MAX_BODY_SIZE)
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))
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
}

/// Fetch via `request_safe` (no cookies) and return the response components.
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
    let download_note = safe_resp.cap_note();
    Ok(FetchedPage {
        status: safe_resp.status,
        content_type: safe_resp.content_type,
        headers: safe_resp.headers,
        body: safe_resp.body,
        elapsed,
        download_note,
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
    let download_note = safe_resp.cap_note();
    Ok(FetchedPage {
        status: safe_resp.status,
        content_type: safe_resp.content_type,
        headers: safe_resp.headers,
        body: safe_resp.body,
        elapsed,
        download_note,
    })
}

/// Fetch a URL using a session-owned `reqwest::Client` whose cookie jar
/// already contains the session's cookies.
///
/// The URL is SSRF-validated before dispatch. Session clients use a redirect
/// policy that validates every redirect target, and response bodies are capped.
pub(crate) async fn fetch_with_session_response(
    session_client: &reqwest::Client,
    url: &str,
    start: Instant,
) -> Result<FetchedPage, CallToolError> {
    validate_tool_url(url)?;
    let response = session_client
        .get(url)
        .send()
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))?;
    let elapsed = start.elapsed();
    let status = response.status();
    let version = response.version();
    let final_url = response.url().clone();
    let ct = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("text/html")
        .to_string();
    let hdrs: Vec<(String, String)> = response
        .headers()
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("<binary>").to_string()))
        .collect();
    let (bytes, truncated) = read_response_flagged(response).await?;
    // The same partial-206 and cap checks as the `request_safe` paths.
    let resp = nab::http_client::SafeFetchResponse {
        status,
        version,
        url: final_url,
        content_type: ct,
        headers: hdrs,
        body: bytes,
        truncated,
        // Not tracked by the session client; `cap_note` does not read it.
        redirect_count: 0,
    };
    let download_note = resp.cap_note();
    Ok(FetchedPage {
        status,
        content_type: resp.content_type,
        headers: resp.headers,
        body: resp.body,
        elapsed,
        download_note,
    })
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
    tokio::task::spawn_blocking(move || {
        router.convert_with_url(&bytes_clone, &ct_clone, Some(&url_clone))
    })
    .await
    .map_err(|e| CallToolError::from_message(e.to_string()))?
    .map_err(|e| CallToolError::from_message(e.to_string()))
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

/// Write the response status/timing/header summary to `output`.
pub(crate) fn write_response_summary(
    output: &mut String,
    status: reqwest::StatusCode,
    elapsed: std::time::Duration,
    show_headers: bool,
    response_headers: &[(String, String)],
) {
    output.push_str("\n📊 Response:\n");
    let _ = writeln!(output, "   Status: {status}");
    let _ = writeln!(output, "   Time: {:.2}ms", elapsed.as_secs_f64() * 1000.0);

    if show_headers {
        output.push_str("\n📋 Headers:\n");
        for (name, value) in response_headers {
            let _ = writeln!(output, "   {name}: {value}");
        }
    }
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
    let test_start = Instant::now();
    match client.fetch(url).await {
        Ok(response) => {
            let body = response.text().await.unwrap_or_default();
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
            let _ = writeln!(output, "❌ {e}");
        }
    }
}

/// Run the TLS 1.3 validation test.
pub(crate) async fn run_tls_test(client: &AcceleratedClient, output: &mut String) {
    output.push_str("3️⃣  TLS 1.3 (cloudflare.com)... ");
    let test_start = Instant::now();
    match client.fetch("https://www.cloudflare.com").await {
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
            let _ = writeln!(output, "❌ {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{resolve_cookie_browser_name_with, write_body_info};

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
}
