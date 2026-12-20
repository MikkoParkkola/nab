// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! Google Workspace content extraction (Docs, Sheets, Slides).
//!
//! Exports documents via the Google export API using browser cookies for
//! authentication. Supports:
//! - Google Docs → HTML export (converted to markdown) + OOXML for comments/suggestions
//!   - Note: Multi-tab discovery is not supported — Google renders tab metadata via
//!     JavaScript so it is absent from the initial HTML. The export API's `&tab=t.X`
//!     parameter requires the opaque tab ID which is only available after JS execution.
//!     Sequential IDs (`t.0`, `t.1`) do not exist; PDF/HTML without a tab parameter
//!     exports only the default tab. The single-export path returns the first/default tab.
//! - Google Sheets → XLSX export parsed to extract all sheets with proper names + cell data
//!   - Falls back to CSV export if XLSX parsing fails
//! - Google Slides → plain-text export + OOXML for comments
//!
//! Requires browser cookies (`--cookies brave` etc.). Without cookies the export
//! endpoint returns an HTTP 302 redirect to Google's login page, and the provider
//! falls through to the normal HTML fetch path.
//!
//! # Example
//!
//! ```rust,no_run
//! use nab::site::{SiteProvider, google::GoogleWorkspaceProvider};
//! use nab::AcceleratedClient;
//!
//! # async fn example() -> anyhow::Result<()> {
//! let client = AcceleratedClient::new()?;
//! let provider = GoogleWorkspaceProvider;
//!
//! let content = provider.extract(
//!     "https://docs.google.com/document/d/DOCID/edit",
//!     &client,
//!     Some("SID=abc; HSID=def"),
//!     None,
//! ).await?;
//!
//! println!("{}", content.markdown);
//! # Ok(())
//! # }
//! ```

pub mod ooxml;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;

use super::{SiteContent, SiteMetadata, SiteProvider};
use crate::http_client::AcceleratedClient;
use ooxml::{
    append_xlsx_comments_from_bytes, csv_to_markdown, parse_docx_comments, parse_pptx_comments,
    xlsx_to_all_sheets_markdown,
};

// ─── Document kind ─────────────────────────────────────────────────────────────

/// Document kind as inferred from the URL path segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DocKind {
    Doc,
    Sheet,
    Slide,
}

impl DocKind {
    fn path_segment(self) -> &'static str {
        match self {
            Self::Doc => "document",
            Self::Sheet => "spreadsheets",
            Self::Slide => "presentation",
        }
    }

    fn platform_label(self) -> &'static str {
        match self {
            Self::Doc => "Google Docs",
            Self::Sheet => "Google Sheets",
            Self::Slide => "Google Slides",
        }
    }
}

/// Parsed components from a Google Workspace URL.
#[derive(Debug)]
struct GoogleDocUrl {
    id: String,
    kind: DocKind,
    /// Multi-account index N from a `u/{N}` path segment; export requests keep
    /// it so the cookie session reads the document as the same account.
    account: Option<String>,
}

impl GoogleDocUrl {
    /// Export URL for this document: `https://docs.google.com/{kind}[/u/{N}]/d/{id}/export?{query}`.
    fn export_url(&self, query: &str) -> String {
        let kind = self.kind.path_segment();
        let id = &self.id;
        match &self.account {
            Some(n) => format!("https://docs.google.com/{kind}/u/{n}/d/{id}/export?{query}"),
            None => format!("https://docs.google.com/{kind}/d/{id}/export?{query}"),
        }
    }
}

/// Parse a Google Workspace URL into its components.
fn parse_google_url(url: &str) -> Option<GoogleDocUrl> {
    let parsed = crate::util::http_url_on_host(url, &["docs.google.com"])?;
    // `/{kind}/d/{id}`, optionally after a Workspace prefix such as `/a/{domain}`
    // and with a multi-account `u/{N}` either between kind and `d` or just
    // before the kind.
    let segments: Vec<&str> = parsed.path_segments()?.collect();
    let account_at = |s: &[&str]| match s {
        [u, n, ..] if u.eq_ignore_ascii_case("u") && n.bytes().all(|b| b.is_ascii_digit()) => {
            (!n.is_empty()).then(|| (*n).to_string())
        }
        _ => None,
    };
    (0..segments.len()).find_map(|i| {
        let kind = match segments[i].to_ascii_lowercase().as_str() {
            "document" => DocKind::Doc,
            "spreadsheets" => DocKind::Sheet,
            "presentation" => DocKind::Slide,
            _ => return None,
        };
        let mut rest = &segments[i + 1..];
        let mut account = None;
        if let Some(n) = account_at(rest) {
            account = Some(n);
            rest = &rest[2..];
        } else if i >= 2 {
            account = account_at(&segments[i - 2..i]);
        }
        match rest {
            [d, id, ..] if d.eq_ignore_ascii_case("d") && !id.is_empty() => Some(GoogleDocUrl {
                id: (*id).to_string(),
                kind,
                account,
            }),
            _ => None,
        }
    })
}

// ─── Provider ─────────────────────────────────────────────────────────────────

/// Google Workspace content provider (Docs, Sheets, Slides).
pub struct GoogleWorkspaceProvider;

#[async_trait]
impl SiteProvider for GoogleWorkspaceProvider {
    fn name(&self) -> &'static str {
        "google-workspace"
    }

    fn matches(&self, url: &str) -> bool {
        parse_google_url(url).is_some()
    }

    async fn extract(
        &self,
        url: &str,
        _client: &AcceleratedClient,
        cookies: Option<&str>,
        _prefetched_html: Option<&[u8]>,
    ) -> Result<SiteContent> {
        let cookie_header = match cookies {
            Some(c) if !c.is_empty() => c,
            _ => bail!(
                "Google Workspace provider requires browser cookies. \
                 Use --cookies brave (or chrome/firefox/safari)."
            ),
        };

        let parsed = parse_google_url(url).context("Failed to parse Google Workspace URL")?;

        match parsed.kind {
            DocKind::Doc => extract_doc(&parsed, url, cookie_header).await,
            DocKind::Sheet => extract_sheet(&parsed, url, cookie_header).await,
            DocKind::Slide => extract_slide(&parsed, url, cookie_header).await,
        }
    }
}

// ─── HTTP helper ──────────────────────────────────────────────────────────────

/// Redirect policy for the export client. A hop to a sign-in page ends the
/// chain (the cookie was not accepted); every other hop goes through `guard`.
fn google_redirect_policy(guard: crate::http_client::SsrfGuard) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        let target = attempt.url().as_str();
        if target.contains("accounts.google.com") || target.contains("/signin") {
            return attempt.stop();
        }
        match guard.check_hop(attempt.url()) {
            Ok(()) => attempt.follow(),
            Err(error) => attempt.error(error),
        }
    })
}

/// Refuses an export URL whose host is a configured proxy's own name, before
/// the request is built (the redirect policy above covers the later hops).
fn check_export_url(guard: &crate::http_client::SsrfGuard, export_url: &str) -> Result<()> {
    let url = url::Url::parse(export_url)
        .with_context(|| format!("invalid export URL '{export_url}'"))?;
    guard.refuse_proxy_name(&url)?;
    Ok(())
}

/// Fetch a Google export URL and return the raw bytes.
async fn fetch_export(export_url: &str, cookie_header: &str) -> Result<bytes::Bytes> {
    // Guarded like every nab client (MIK-11358): connections resolve through
    // the SSRF policy and each redirect hop is checked.
    let guard = crate::http_client::SsrfGuard::new(
        crate::ssrf::SsrfPolicy::from_env(),
        &crate::http_client::Route::Environment,
    );
    check_export_url(&guard, export_url)?;
    let builder = guard.apply(crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2));
    let google_client = builder
        .gzip(true)
        .brotli(true)
        .redirect(google_redirect_policy(guard))
        .build()
        .context("Failed to build Google export client")?;

    let response = google_client
        .get(export_url)
        .header("Cookie", cookie_header)
        .header(
            "User-Agent",
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
             AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        )
        .send()
        .await
        .context("Failed to fetch Google export URL")?;

    let status = response.status();
    if status.is_redirection() {
        let location = response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("unknown");
        bail!(
            "Google export redirected to login at {location} (HTTP {status}). \
             Check that cookies are valid and not expired."
        );
    }
    if !status.is_success() {
        bail!("Google export returned HTTP {status} for {export_url}");
    }

    read_export(response).await
}

/// The most a Google export is read as: 100 MiB, ten times the page cap. A
/// spreadsheet near Google's size limits exports well past 10 MiB (xlsx, and
/// the csv fallback of the same sheet), and the extractor parses the bytes in
/// memory anyway, so this bound is a memory guard, not a policy: an export
/// that works today keeps working, and a runaway answer is still refused,
/// naming the cap (MIK-11469).
const GOOGLE_EXPORT_MAX_BYTES: usize = 100 * 1024 * 1024;

/// The body of an export answer under [`GOOGLE_EXPORT_MAX_BYTES`].
async fn read_export(response: reqwest::Response) -> Result<bytes::Bytes> {
    read_export_to(response, GOOGLE_EXPORT_MAX_BYTES).await
}

/// [`read_export`] under a cap the caller names (a test names a small one, so
/// no test holds 100 MiB).
async fn read_export_to(response: reqwest::Response, cap: usize) -> Result<bytes::Bytes> {
    crate::http_client::read_bytes_capped_to(response, cap)
        .await
        .context("Failed to read Google export response body")
}

// ─── Google Docs ──────────────────────────────────────────────────────────────

async fn extract_doc(
    doc: &GoogleDocUrl,
    canonical_url: &str,
    cookie_header: &str,
) -> Result<SiteContent> {
    let (markdown_content, title) = export_doc_single(doc, cookie_header).await?;
    let mut markdown = markdown_content;
    append_doc_comments(doc, cookie_header, &mut markdown).await;

    Ok(SiteContent {
        markdown,
        metadata: SiteMetadata {
            author: None,
            title,
            published: None,
            platform: DocKind::Doc.platform_label().to_string(),
            canonical_url: canonical_url.to_string(),
            media_urls: vec![],
            engagement: None,
        },
    })
}

/// Export a single-tab Google Doc as HTML markdown. Returns `(markdown, title)`.
async fn export_doc_single(
    doc: &GoogleDocUrl,
    cookie_header: &str,
) -> Result<(String, Option<String>)> {
    let html_url = doc.export_url("format=html");
    let html_bytes = fetch_export(&html_url, cookie_header).await?;
    let html = String::from_utf8_lossy(&html_bytes);
    let title = extract_html_title(&html);

    let content_router = crate::content::ContentRouter::new();
    let converted = content_router
        .convert(html_bytes.as_ref(), "text/html")
        .context("Failed to convert Google Doc HTML to markdown")?;

    Ok((converted.markdown, title))
}

/// Fetch `.docx` and append parsed comments/suggestions to `markdown`.
async fn append_doc_comments(doc: &GoogleDocUrl, cookie_header: &str, markdown: &mut String) {
    let docx_url = doc.export_url("format=docx");
    match fetch_export(&docx_url, cookie_header).await {
        Ok(docx_bytes) => match parse_docx_comments(&docx_bytes) {
            Ok(annotations) if !annotations.is_empty() => {
                markdown.push_str("\n\n---\n\n## Comments & Suggestions\n\n");
                for annotation in &annotations {
                    markdown.push_str(annotation);
                    markdown.push('\n');
                }
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("Failed to parse .docx comments: {e}"),
        },
        Err(e) => tracing::debug!("Skipping .docx comments: {e:#}"),
    }
}

/// Extract `<title>` content from HTML.
fn extract_html_title(html: &str) -> Option<String> {
    let start = html.find("<title")?;
    let open_end = html[start..].find('>')? + start + 1;
    let close = html[open_end..].find("</title>")? + open_end;
    let raw = html[open_end..close].trim().to_string();
    if raw.is_empty() { None } else { Some(raw) }
}

// ─── Google Sheets ────────────────────────────────────────────────────────────

async fn extract_sheet(
    doc: &GoogleDocUrl,
    canonical_url: &str,
    cookie_header: &str,
) -> Result<SiteContent> {
    let xlsx_url = doc.export_url("format=xlsx");
    let xlsx_bytes = fetch_export(&xlsx_url, cookie_header).await?;

    let markdown_content = match xlsx_to_all_sheets_markdown(&xlsx_bytes) {
        Ok(md) if !md.is_empty() => md,
        Ok(_) | Err(_) => {
            tracing::debug!("xlsx parsing produced no content, falling back to CSV");
            let csv_url = doc.export_url("format=csv");
            let csv_bytes = fetch_export(&csv_url, cookie_header).await?;
            csv_to_markdown(&String::from_utf8_lossy(&csv_bytes))
        }
    };

    let mut markdown = markdown_content;
    append_xlsx_comments_from_bytes(&xlsx_bytes, &mut markdown);

    Ok(SiteContent {
        markdown,
        metadata: SiteMetadata {
            author: None,
            title: None,
            published: None,
            platform: DocKind::Sheet.platform_label().to_string(),
            canonical_url: canonical_url.to_string(),
            media_urls: vec![],
            engagement: None,
        },
    })
}

// ─── Google Slides ────────────────────────────────────────────────────────────

async fn extract_slide(
    doc: &GoogleDocUrl,
    canonical_url: &str,
    cookie_header: &str,
) -> Result<SiteContent> {
    let txt_url = doc.export_url("format=txt");
    let txt_bytes = fetch_export(&txt_url, cookie_header).await?;
    let slide_text = String::from_utf8_lossy(&txt_bytes).into_owned();

    let mut markdown = format!("## Presentation Notes\n\n{slide_text}");

    let pptx_url = doc.export_url("format=pptx");
    match fetch_export(&pptx_url, cookie_header).await {
        Ok(pptx_bytes) => match parse_pptx_comments(&pptx_bytes) {
            Ok(comments) if !comments.is_empty() => {
                markdown.push_str("\n\n---\n\n## Comments\n\n");
                for comment in &comments {
                    markdown.push_str(comment);
                    markdown.push('\n');
                }
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("Failed to parse .pptx comments: {e}"),
        },
        Err(e) => tracing::debug!("Skipping .pptx comments: {e:#}"),
    }

    Ok(SiteContent {
        markdown,
        metadata: SiteMetadata {
            author: None,
            title: None,
            published: None,
            platform: DocKind::Slide.platform_label().to_string(),
            canonical_url: canonical_url.to_string(),
            media_urls: vec![],
            engagement: None,
        },
    })
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_google_docs_urls() {
        let p = GoogleWorkspaceProvider;
        assert!(p.matches("https://docs.google.com/document/d/1ABC123/edit"));
        assert!(p.matches("https://docs.google.com/document/d/1ABC123/view"));
        assert!(p.matches("https://DOCS.GOOGLE.COM/document/d/1ABC123/edit"));
    }

    #[test]
    fn matches_google_sheets_urls() {
        let p = GoogleWorkspaceProvider;
        assert!(p.matches("https://docs.google.com/spreadsheets/d/1XYZ/edit#gid=0"));
        assert!(p.matches("https://docs.google.com/spreadsheets/d/1XYZ/view"));
    }

    #[test]
    fn matches_google_slides_urls() {
        let p = GoogleWorkspaceProvider;
        assert!(p.matches("https://docs.google.com/presentation/d/1PQR/edit"));
        assert!(p.matches("https://docs.google.com/presentation/d/1PQR/present"));
    }

    #[test]
    fn does_not_match_non_google_docs_urls() {
        let p = GoogleWorkspaceProvider;
        assert!(!p.matches("https://google.com/document/d/1ABC"));
        assert!(!p.matches("https://drive.google.com/file/d/1ABC"));
        assert!(!p.matches("https://docs.google.com/forms/d/1ABC"));
        assert!(!p.matches("https://example.com/document/d/1ABC"));
    }

    #[test]
    fn does_not_match_other_hosts_that_contain_docs_google_com() {
        let p = GoogleWorkspaceProvider;
        for url in [
            "https://docs.google.com.evil.example/document/d/1ABC/edit",
            "https://evil.example/docs.google.com/document/d/1ABC/edit",
            "https://evil.example/?u=docs.google.com/document/d/1ABC",
            "https://notdocs.google.com/document/d/1ABC/edit",
        ] {
            assert!(!p.matches(url), "{url}");
            assert!(parse_google_url(url).is_none(), "{url}");
        }
    }

    #[test]
    fn parse_google_doc_url_extracts_id_and_kind() {
        let parsed = parse_google_url(
            "https://docs.google.com/document/d/1BxiMVs0XRA5nFMdKvBdBZjgmUUqptlbs74OgVE2upms/edit",
        )
        .unwrap();
        assert_eq!(parsed.id, "1BxiMVs0XRA5nFMdKvBdBZjgmUUqptlbs74OgVE2upms");
        assert_eq!(parsed.kind, DocKind::Doc);
    }

    #[test]
    fn parse_google_sheet_url_extracts_id_and_kind() {
        let parsed =
            parse_google_url("https://docs.google.com/spreadsheets/d/1abc_XYZ/edit#gid=0").unwrap();
        assert_eq!(parsed.id, "1abc_XYZ");
        assert_eq!(parsed.kind, DocKind::Sheet);
    }

    #[test]
    fn parse_google_slide_url_extracts_id_and_kind() {
        let parsed =
            parse_google_url("https://docs.google.com/presentation/d/1pptID/present").unwrap();
        assert_eq!(parsed.id, "1pptID");
        assert_eq!(parsed.kind, DocKind::Slide);
    }

    #[test]
    fn parse_google_url_strips_query_params_from_id() {
        let parsed =
            parse_google_url("https://docs.google.com/document/d/DOCID123/export?format=html")
                .unwrap();
        assert_eq!(parsed.id, "DOCID123");
    }

    #[test]
    fn parse_google_url_accepts_multi_account_u_n_links() {
        for (url, kind) in [
            (
                "https://docs.google.com/document/u/0/d/DOCID9/edit",
                DocKind::Doc,
            ),
            (
                "https://docs.google.com/spreadsheets/u/12/d/DOCID9/edit#gid=0",
                DocKind::Sheet,
            ),
            (
                "https://docs.google.com/presentation/u/1/d/DOCID9/present",
                DocKind::Slide,
            ),
        ] {
            let parsed = parse_google_url(url).unwrap_or_else(|| panic!("{url}"));
            assert_eq!(parsed.id, "DOCID9", "{url}");
            assert_eq!(parsed.kind, kind, "{url}");
        }
        // `u` must be followed by a numeric account index.
        assert!(parse_google_url("https://docs.google.com/document/u/x/d/DOCID9/edit").is_none());
        assert!(parse_google_url("https://docs.google.com/document/u/d/DOCID9/edit").is_none());
    }

    #[test]
    fn export_urls_keep_the_account_index() {
        for (url, expected) in [
            (
                "https://docs.google.com/document/u/0/d/DOCID9/edit",
                "https://docs.google.com/document/u/0/d/DOCID9/export?format=html",
            ),
            (
                "https://docs.google.com/spreadsheets/u/12/d/DOCID9/edit",
                "https://docs.google.com/spreadsheets/u/12/d/DOCID9/export?format=html",
            ),
            // Workspace prefix together with the account index.
            (
                "https://docs.google.com/a/example.com/presentation/u/2/d/DOCID9/edit",
                "https://docs.google.com/presentation/u/2/d/DOCID9/export?format=html",
            ),
            // Account index before the kind.
            (
                "https://docs.google.com/u/3/document/d/DOCID9/edit",
                "https://docs.google.com/document/u/3/d/DOCID9/export?format=html",
            ),
            // No account index: unchanged shape.
            (
                "https://docs.google.com/document/d/DOCID9/edit",
                "https://docs.google.com/document/d/DOCID9/export?format=html",
            ),
        ] {
            let parsed = parse_google_url(url).unwrap_or_else(|| panic!("{url}"));
            assert_eq!(parsed.export_url("format=html"), expected, "{url}");
        }
    }

    #[test]
    fn parse_google_url_returns_none_for_non_workspace_urls() {
        assert!(parse_google_url("https://drive.google.com/file/d/1ABC").is_none());
        assert!(parse_google_url("https://google.com/document/d/1ABC").is_none());
    }

    #[test]
    fn doc_kind_platform_labels_are_correct() {
        assert_eq!(DocKind::Doc.platform_label(), "Google Docs");
        assert_eq!(DocKind::Sheet.platform_label(), "Google Sheets");
        assert_eq!(DocKind::Slide.platform_label(), "Google Slides");
    }

    #[test]
    fn extract_html_title_finds_title_tag() {
        let html = "<html><head><title>My Document - Google Docs</title></head></html>";
        assert_eq!(
            extract_html_title(html),
            Some("My Document - Google Docs".to_string())
        );
    }

    #[test]
    fn extract_html_title_returns_none_when_missing() {
        assert!(extract_html_title("<html><body>no title</body></html>").is_none());
    }

    /// The export answer of a local server, as `fetch_export` would hold it.
    async fn export_answer(port: u16) -> reqwest::Response {
        crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://127.0.0.1:{port}/export"))
            .send()
            .await
            .expect("the loopback server answers")
    }

    /// MIK-11469: an export just over the 10 MiB page cap is read whole (a
    /// large spreadsheet keeps working: the control, it passes without the
    /// change too).
    #[tokio::test]
    async fn an_export_a_little_over_the_page_cap_is_read_whole() {
        use crate::test_loopback::{http_reply, serve_reply};
        let size = crate::ssrf::DEFAULT_MAX_BODY_SIZE + 4096;
        let (port, _) = serve_reply(http_reply("200 OK", "", &vec![b'x'; size]));
        let bytes = read_export(export_answer(port).await)
            .await
            .expect("an export under the export cap reads");
        assert_eq!(bytes.len(), size);
    }

    /// MIK-11469: an export that never stops is refused at the cap it is read
    /// under, the error names that cap, and the read ends there instead of
    /// waiting for the end of the body. The test names a small cap (2 MiB), so
    /// it holds almost nothing; the real constant is pinned by its value and
    /// by the control above, which a 10 MiB constant would fail.
    #[tokio::test]
    async fn an_export_past_its_cap_is_refused_naming_the_cap() {
        use crate::http_client::BodyTooLarge;
        use crate::test_loopback::serve_stalling;
        let small = 2 * 1024 * 1024;
        let (port, _) = serve_stalling(small + 1);
        let read = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            read_export_to(export_answer(port).await, small),
        )
        .await
        .expect("the cap ended the read; waiting for the end of the body did not");
        let refused = read.expect_err("the body passed the cap");
        let cap = refused
            .chain()
            .find_map(|cause| cause.downcast_ref::<BodyTooLarge>())
            .map(|too_large| too_large.cap);
        assert_eq!(cap, Some(small), "{refused:#}");
    }

    /// The export cap is 100 MiB, ten times the page cap.
    #[test]
    fn the_export_cap_is_a_hundred_mib() {
        assert_eq!(GOOGLE_EXPORT_MAX_BYTES, 104_857_600);
        assert_eq!(
            GOOGLE_EXPORT_MAX_BYTES,
            10 * crate::ssrf::DEFAULT_MAX_BODY_SIZE
        );
    }

    /// A proxy fixture that answers the requests it gets, in order, with
    /// `answers` and records each request line. Returns the proxy URL, the
    /// recorded lines and the server task.
    async fn scripted_proxy(
        answers: Vec<&'static str>,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = std::sync::Arc::clone(&lines);
        let server = tokio::spawn(async move {
            for answer in answers {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buffer = [0_u8; 2048];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let first = text.lines().next().unwrap_or_default().to_owned();
                recorded.lock().unwrap().push(first);
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });
        (proxy, lines, server)
    }

    fn export_client(proxy: &str) -> reqwest::Client {
        let guard = crate::http_client::SsrfGuard::new(
            crate::ssrf::SsrfPolicy::deny_all(),
            &crate::http_client::Route::Proxy(proxy.to_owned()),
        );
        crate::tls::reqwest_builder(crate::tls::Alpn::Http1)
            .proxy(reqwest::Proxy::all(proxy).unwrap())
            .redirect(google_redirect_policy(guard))
            .build()
            .unwrap()
    }

    /// MIK-11415 PROXY.2: the export client's redirect policy follows a hop to
    /// a name a resolving proxy carries without a local lookup. The fixture
    /// sees the start request and then the redirect target, in that order.
    #[tokio::test]
    async fn the_export_redirect_makes_no_name_lookup_through_a_resolving_proxy() {
        let (proxy, lines, server) = scripted_proxy(vec![
            "HTTP/1.1 302 Found\r\nLocation: http://google-hop.test/landing\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nlanded",
        ])
        .await;
        let lookups = crate::ssrf::test_lookup::register(
            "google-hop.test",
            std::time::Duration::ZERO,
            vec![std::net::IpAddr::V4(std::net::Ipv4Addr::new(
                93, 184, 216, 34,
            ))],
        );
        let outcome = export_client(&proxy).get("http://start.test/").send().await;
        let body = match outcome {
            Ok(response) => response.text().await.unwrap_or_default(),
            Err(error) => format!("error: {error:#}"),
        };
        server.abort();
        assert_eq!(body, "landed", "the redirect was not followed");
        assert_eq!(
            *lines.lock().unwrap(),
            [
                "GET http://start.test/ HTTP/1.1",
                "GET http://google-hop.test/landing HTTP/1.1"
            ],
            "the requests the proxy saw"
        );
        assert_eq!(
            lookups.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the redirect callback looked the name up"
        );
    }

    /// A redirect to a sign-in page ends the chain: the client returns the
    /// redirect response itself and sends no second request.
    #[tokio::test]
    async fn the_export_redirect_stops_at_a_sign_in_page() {
        let (proxy, lines, server) = scripted_proxy(vec![
            "HTTP/1.1 302 Found\r\nLocation: http://accounts.google.com/signin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ])
        .await;
        let response = export_client(&proxy)
            .get("http://start.test/")
            .send()
            .await
            .expect("the redirect response is returned");
        server.abort();
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
        assert_eq!(
            *lines.lock().unwrap(),
            ["GET http://start.test/ HTTP/1.1"],
            "no request went to the sign-in page"
        );
    }

    /// MIK-11415: the export URL is refused when its host is a configured
    /// proxy's own name, like a redirect hop; any other host is not.
    #[test]
    fn the_export_url_is_refused_when_it_is_a_proxys_own_name() {
        let guard = crate::http_client::SsrfGuard::exempting_for_test(&["docs.google.com"]);
        let error = check_export_url(
            &guard,
            "https://Docs.Google.com/document/d/x/export?format=txt",
        )
        .expect_err("the export host is the proxy's name");
        assert!(
            format!("{error:#}").contains("name of a configured proxy"),
            "{error:#}"
        );
        assert!(check_export_url(&guard, "https://sheets.google.com/x").is_ok());
        assert!(check_export_url(&guard, "not a url").is_err());
    }
}
