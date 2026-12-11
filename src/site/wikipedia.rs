// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! Wikipedia article extraction via the public REST `page/html` endpoint.
//!
//! The REST `page/summary` endpoint returns only the lead paragraph, so the
//! article body comes from `page/html` and goes through the shared HTML to
//! markdown converter.  No authentication required.

use anyhow::Result;
use async_trait::async_trait;

use super::{SiteContent, SiteProvider};
use crate::http_client::AcceleratedClient;

/// Wikipedia article provider (`https://<lang>.wikipedia.org/wiki/<title>`).
pub struct WikipediaProvider;

#[async_trait]
impl SiteProvider for WikipediaProvider {
    fn name(&self) -> &'static str {
        "wikipedia"
    }

    fn matches(&self, url: &str) -> bool {
        todo!("MIK-11311: {url}")
    }

    async fn extract(
        &self,
        url: &str,
        _client: &AcceleratedClient,
        _cookies: Option<&str>,
        _prefetched_html: Option<&[u8]>,
    ) -> Result<SiteContent> {
        todo!("MIK-11311: {url}")
    }
}

/// REST `page/html` URL for an article URL, `None` when it is not an article.
fn page_html_url(url: &str) -> Option<String> {
    todo!("MIK-11311: {url}")
}

/// Convert a `page/html` response body into site content.
fn article_content(html: &str, url: &str) -> SiteContent {
    todo!("MIK-11311: {} {url}", html.len())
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
    }

    #[test]
    fn article_has_body_headings_not_just_the_lead() {
        let md = article_content(REST_PAGE, URL).markdown;
        assert!(md.starts_with("# Rust (programming language)"), "{}", &md[..80]);
        for heading in ["History", "Syntax and features", "Hello World program"] {
            assert!(md.contains(heading), "missing heading {heading}");
        }
        assert!(md.len() > 50_000, "only {} bytes", md.len());
    }

    #[test]
    fn article_has_no_markup_or_page_chrome_noise() {
        let md = article_content(REST_PAGE, URL).markdown;
        for noise in ["<sup", "data-mw", "typeof=", "Retrieved from", "Edit links"] {
            assert!(!md.contains(noise), "noise {noise} leaked");
        }
    }

    #[test]
    fn metadata_names_the_article() {
        let c = article_content(REST_PAGE, URL);
        assert_eq!(c.metadata.platform, "Wikipedia");
        assert_eq!(c.metadata.canonical_url, URL);
        assert_eq!(c.metadata.title.as_deref(), Some("Rust (programming language)"));
    }
}
