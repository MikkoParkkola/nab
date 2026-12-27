// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Wikipedia article extraction via the public REST `page/html` endpoint.
//!
//! The REST `page/summary` endpoint returns only the lead paragraph, so the
//! article body comes from `page/html` and goes through the shared HTML to
//! markdown converter.  No authentication required.

use std::sync::LazyLock;

use anyhow::{Context, Result};
use async_trait::async_trait;
use scraper::{Html, Selector};
use url::Url;

use super::{SiteContent, SiteMetadata, SiteProvider};
use crate::content::html::html_to_md;
use crate::http_client::AcceleratedClient;

/// Wikipedia article provider (`https://<lang>.wikipedia.org/wiki/<title>`).
pub struct WikipediaProvider;

#[async_trait]
impl SiteProvider for WikipediaProvider {
    fn name(&self) -> &'static str {
        "wikipedia"
    }

    fn matches(&self, url: &str) -> bool {
        page_html_url(url).is_some()
    }

    async fn extract(
        &self,
        url: &str,
        client: &AcceleratedClient,
        _cookies: Option<&str>,
        _prefetched_html: Option<&[u8]>,
    ) -> Result<SiteContent> {
        let api_url = page_html_url(url).context("not a Wikipedia article URL")?;
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::USER_AGENT,
            reqwest::header::HeaderValue::from_static(
                "nab/0.5 (https://github.com/MikkoParkkola/nab)",
            ),
        );
        headers.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("text/html"),
        );
        let response = client
            .get_checked(&api_url, headers)
            .await
            .with_context(|| format!("failed to fetch Wikipedia article '{api_url}'"))?;
        article_from_reply(&response, &api_url, url)
    }
}

/// The article an answer carries, or the error it stands for: a login or
/// rate-limit status gets the named error, as the rule readers give; any
/// other non-success status, or a body cut at the size cap, is an error.
fn article_from_reply(
    response: &crate::http_client::SafeFetchResponse,
    api_url: &str,
    url: &str,
) -> Result<SiteContent> {
    let status = response.status.as_u16();
    if matches!(status, 401 | 403 | 429) {
        return Err(anyhow::Error::new(super::ReaderRefused {
            reader: "wikipedia".to_string(),
            status,
            cookies_sent: false,
        }));
    }
    anyhow::ensure!(
        response.status.is_success(),
        "HTTP error for Wikipedia article '{api_url}': {status}"
    );
    if let Some(note) = response.cap_note() {
        anyhow::bail!("Wikipedia article '{api_url}' gave an incomplete answer: {note}");
    }
    let html = response.text_lossy();
    // Sanitizing and conversion walk the tree recursively.
    Ok(crate::content::depth::guarded(&html, || {
        article_content(&html, url)
    })?)
}

/// Edition (`en`, `simple`, `zh-min-nan`) and encoded title of an article
/// URL, `None` when it is not one.
fn article_parts(url: &str) -> Option<(String, String)> {
    let parsed = Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let edition = host.strip_suffix(".wikipedia.org")?;
    // `en.m.wikipedia.org` is the mobile host of the `en` edition; editions
    // such as `simple` and `zh-min-nan` are longer than two or three letters.
    let lang = edition.strip_suffix(".m").unwrap_or(edition);
    if lang.is_empty()
        || lang.starts_with('-')
        || lang.ends_with('-')
        || !lang.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
    {
        return None;
    }
    let title = parsed
        .path()
        .strip_prefix("/wiki/")
        .filter(|t| !t.is_empty())?;
    Some((lang.to_string(), title.to_string()))
}

/// REST `page/html` URL for an article URL, `None` when it is not an article.
fn page_html_url(url: &str) -> Option<String> {
    let (lang, title) = article_parts(url)?;
    Some(format!(
        "https://{lang}.wikipedia.org/api/rest_v1/page/html/{title}"
    ))
}

/// Page chrome that is not article prose: the infobox and navboxes, hatnotes,
/// print-hidden and metadata blocks, the reference list, citation markers
/// (`<sup typeof="mw:Extension/ref" data-mw=...>`, which the converter would
/// pass through as raw HTML), figures, styles and the document title.
static CHROME: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(
        "title, style, link, figure, table.infobox, .navbox, .hatnote, .noprint, .metadata, \
         .mw-references-wrap, .reflist, sup.reference, sup[typeof~='mw:Extension/ref']",
    )
    .expect("static chrome selector")
});
static TITLE: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("title").expect("static title selector"));

/// Convert a `page/html` response body into site content.
///
/// Uses the whole-document converter, not readability: readability keeps one
/// block of the page and drops the lead or the later sections.
fn article_content(html: &str, url: &str) -> SiteContent {
    // Page text is user-editable: apply the ingestion sanitizer every other
    // HTML path applies before the page reaches an agent.
    let (html, _report) = crate::security::sanitize(html);
    // Parsoid writes internal links as `./Title`; make them absolute so the
    // markdown stands on its own.
    let html = match article_parts(url) {
        Some((lang, _)) => {
            let base = format!("href=\"https://{lang}.wikipedia.org/wiki/");
            html.replace("href=\"./", &base)
        }
        None => html,
    };
    let mut document = Html::parse_document(&html);
    let title = document
        .select(&TITLE)
        .next()
        .map(|t| t.text().collect::<String>())
        .filter(|t| !t.is_empty());
    let chrome: Vec<_> = document.select(&CHROME).map(|el| el.id()).collect();
    for id in chrome {
        if let Some(mut node) = document.tree.get_mut(id) {
            node.detach();
        }
    }
    // `html_to_md`, not `html_to_markdown`: the latter's line filter drops
    // article lines that merely mention a word like "cookie" and trims code
    // indentation.
    let body = html_to_md(&document.html());
    let markdown = match &title {
        Some(t) => format!("# {t}\n\n{body}"),
        None => body,
    };
    SiteContent {
        markdown,
        metadata: SiteMetadata {
            author: None,
            title,
            published: None,
            platform: "Wikipedia".to_string(),
            canonical_url: url.to_string(),
            media_urls: vec![],
            engagement: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REST_PAGE: &str = include_str!("../../tests/fixtures/wikipedia-rust-rest-page.html");
    const URL: &str = "https://en.wikipedia.org/wiki/Rust_(programming_language)";

    #[test]
    fn matches_article_urls_only() {
        let p = WikipediaProvider;
        assert!(p.matches(URL));
        assert!(p.matches("https://fi.wikipedia.org/wiki/Helsinki"));
        assert!(p.matches("https://en.m.wikipedia.org/wiki/Rust"));
        assert!(p.matches("https://simple.wikipedia.org/wiki/Rust"));
        assert!(p.matches("https://zh-min-nan.wikipedia.org/wiki/Rust"));
        assert!(!p.matches("https://en.wikipedia.org/w/index.php"));
        assert!(!p.matches("https://en.wikipedia.org/"));
        assert!(!p.matches("https://evil.example/wiki/Rust"));
        assert!(!p.matches("https://en.wikipedia.org.evil.example/wiki/Rust"));
    }

    #[test]
    fn page_html_url_uses_full_article_endpoint() {
        assert_eq!(
            page_html_url(&format!("{URL}?action=raw#History")).as_deref(),
            Some("https://en.wikipedia.org/api/rest_v1/page/html/Rust_(programming_language)")
        );
        assert_eq!(
            page_html_url("https://en.m.wikipedia.org/wiki/Rust").as_deref(),
            Some("https://en.wikipedia.org/api/rest_v1/page/html/Rust")
        );
    }

    #[test]
    fn article_has_body_headings_not_just_the_lead() {
        let md = article_content(REST_PAGE, URL).markdown;
        let start: String = md.chars().take(80).collect();
        assert!(md.starts_with("# Rust (programming language)"), "{start}");
        for heading in ["History", "Early years", "Mozilla sponsorship"] {
            assert!(md.contains(heading), "missing heading {heading}");
        }
        assert!(md.len() > 8_000, "only {} bytes", md.len());
    }

    #[test]
    fn internal_links_are_absolute() {
        let md = article_content(REST_PAGE, URL).markdown;
        assert!(
            md.contains("](https://en.wikipedia.org/wiki/Mozilla"),
            "no absolute article link"
        );
        assert!(!md.contains("](./"), "relative link left in the markdown");
    }

    #[test]
    fn article_has_no_markup_or_page_chrome_noise() {
        let md = article_content(REST_PAGE, URL).markdown;
        for noise in ["<sup", "data-mw", "typeof=", "Retrieved from", "Edit links"] {
            let at = md.find(noise).unwrap_or(0);
            let ctx: String = md[at.saturating_sub(100)..].chars().take(300).collect();
            assert!(!md.contains(noise), "noise {noise} leaked near: {ctx:?}");
        }
    }

    #[test]
    fn metadata_names_the_article() {
        let c = article_content(REST_PAGE, URL);
        assert_eq!(c.metadata.platform, "Wikipedia");
        assert_eq!(c.metadata.canonical_url, URL);
        assert_eq!(
            c.metadata.title.as_deref(),
            Some("Rust (programming language)")
        );
    }

    // ---- the answer's outward mapping, on constructed answers ---------------

    fn reply(status: u16, body: &str, truncated: bool) -> crate::http_client::SafeFetchResponse {
        crate::http_client::SafeFetchResponse {
            status: reqwest::StatusCode::from_u16(status).expect("status"),
            version: reqwest::Version::HTTP_11,
            url: Url::parse("https://en.wikipedia.org/api/rest_v1/page/html/Rust").expect("url"),
            content_type: "text/html".to_string(),
            headers: Vec::new(),
            body: bytes::Bytes::copy_from_slice(body.as_bytes()),
            truncated,
            redirect_count: 0,
        }
    }

    #[test]
    fn a_login_or_rate_limit_status_is_the_named_refusal() {
        for status in [401, 403, 429] {
            let error = article_from_reply(&reply(status, "", false), "api", URL)
                .expect_err("a refusal status is an error");
            let refused = error
                .downcast_ref::<super::super::ReaderRefused>()
                .expect("the named refusal");
            assert_eq!(refused.status, status);
        }
    }

    #[test]
    fn another_non_success_status_is_a_plain_error() {
        let error =
            article_from_reply(&reply(404, "", false), "api", URL).expect_err("a 404 is an error");
        assert!(
            error
                .downcast_ref::<super::super::ReaderRefused>()
                .is_none()
        );
        assert!(error.to_string().contains("404"), "{error}");
    }

    #[test]
    fn a_body_cut_at_the_cap_is_not_an_article() {
        let error = article_from_reply(&reply(200, REST_PAGE, true), "api", URL)
            .expect_err("a cut body is an error");
        assert!(error.to_string().contains("incomplete"), "{error}");
    }

    #[test]
    fn a_complete_success_is_the_article() {
        let content = article_from_reply(&reply(200, REST_PAGE, false), "api", URL)
            .expect("a complete answer is an article");
        assert_eq!(content.metadata.canonical_url, URL);
    }

    // ---- the first URL on a proxy route (MIK-11415 PROXY.2, change 1) ------

    /// An article host is the proxy's to resolve: this machine does not look
    /// it up, whatever its own resolver would answer, so the proxy gets the
    /// request and decides.
    #[tokio::test]
    async fn an_article_host_behind_a_resolving_proxy_is_not_looked_up_here() {
        let lookups = crate::ssrf::test_lookup::register(
            "zz-denied.wikipedia.org",
            std::time::Duration::ZERO,
            vec![std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 5))],
        );
        let proxy = crate::test_proxy::serve(|_, _| crate::test_proxy::bad_gateway());
        let _ = WikipediaProvider
            .extract(
                "https://zz-denied.wikipedia.org/wiki/Rust",
                &proxy.guarded_client(),
                None,
                None,
            )
            .await;
        assert_eq!(
            lookups.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a name was looked up on this machine"
        );
        assert_eq!(proxy.seen().len(), 1, "{:?}", proxy.seen());
    }

    /// An allowed host still reaches the proxy, as one `CONNECT` for that
    /// host and port. GUARD.
    #[tokio::test]
    async fn an_allowed_article_host_reaches_the_proxy_once() {
        crate::ssrf::test_lookup::register(
            "zz-allowed.wikipedia.org",
            std::time::Duration::ZERO,
            vec![std::net::IpAddr::V4(std::net::Ipv4Addr::new(
                93, 184, 216, 34,
            ))],
        );
        let proxy = crate::test_proxy::serve(|_, _| crate::test_proxy::bad_gateway());
        let _ = WikipediaProvider
            .extract(
                "https://zz-allowed.wikipedia.org/wiki/Rust",
                &proxy.guarded_client(),
                None,
                None,
            )
            .await;
        let seen = proxy.seen();
        assert_eq!(seen.len(), 1, "{seen:?}");
        let words: Vec<&str> = seen[0].split_whitespace().take(2).collect();
        assert_eq!(words, ["CONNECT", "zz-allowed.wikipedia.org:443"]);
    }
}
