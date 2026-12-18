// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! Hacker News content extraction via Algolia API and Firebase REST API.
//!
//! Uses the official Algolia HN Search API for individual item pages,
//! and the Firebase REST API for front-page listing views.
//!
//! # Example
//!
//! ```rust,no_run
//! use nab::site::{SiteProvider, hackernews::HackerNewsProvider};
//! use nab::AcceleratedClient;
//!
//! # async fn example() -> anyhow::Result<()> {
//! let client = AcceleratedClient::new()?;
//! let provider = HackerNewsProvider;
//!
//! let content = provider.extract(
//!     "https://news.ycombinator.com/item?id=38471822",
//!     &client,
//!     None,
//!     None
//! ).await?;
//!
//! println!("{}", content.markdown);
//! # Ok(())
//! # }
//! ```

use std::fmt::Write as _;

use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::StreamExt as _;
use serde::Deserialize;

use super::{SiteContent, SiteMetadata, SiteProvider, format_number_compact};
use crate::http_client::AcceleratedClient;

/// Number of stories to fetch for front-page listing views.
const FRONT_PAGE_STORY_COUNT: usize = 30;

/// Firebase HN API base URL.
const HN_FIREBASE_BASE: &str = "https://hacker-news.firebaseio.com/v0";

/// Hacker News content provider using Algolia and Firebase APIs.
pub struct HackerNewsProvider;

#[async_trait]
impl SiteProvider for HackerNewsProvider {
    fn name(&self) -> &'static str {
        "hackernews"
    }

    fn matches(&self, url: &str) -> bool {
        // Individual item pages (`/item`) are handled by the `hackernews-item`
        // TOML rule; this provider only handles front-page listing paths.
        front_page_list_type(url).is_some()
    }

    async fn extract(
        &self,
        url: &str,
        client: &AcceleratedClient,
        _cookies: Option<&str>,
        _prefetched_html: Option<&[u8]>,
    ) -> Result<SiteContent> {
        let list = front_page_list_type(url).unwrap_or("topstories");
        fetch_front_page(list, url, client).await
    }
}

/// Map a HN URL to the corresponding Firebase list name.
///
/// Returns `None` unless the host is exactly `news.ycombinator.com` and the
/// path is a recognised front-page listing.
fn front_page_list_type(url: &str) -> Option<&'static str> {
    let parsed = crate::util::http_url_on_host(url, &["news.ycombinator.com"])?;
    match parsed
        .path()
        .trim_end_matches('/')
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "/news" | "/front" => Some("topstories"),
        "/newest" => Some("newstories"),
        "/best" => Some("beststories"),
        "/ask" => Some("askstories"),
        "/show" => Some("showstories"),
        _ => None,
    }
}

// ============================================================================
// Extraction helpers
// ============================================================================

/// Fetch a front-page listing from Firebase and format as a numbered markdown list.
///
/// `list_name` is one of `topstories`, `newstories`, `beststories`, `askstories`,
/// `showstories` — matching the Firebase HN API endpoint names.
async fn fetch_front_page(
    list_name: &str,
    canonical_url: &str,
    client: &AcceleratedClient,
) -> Result<SiteContent> {
    // Step 1: fetch list of story IDs.
    let ids_url = format!("{HN_FIREBASE_BASE}/{list_name}.json");
    tracing::debug!("Fetching HN front page list: {}", ids_url);

    let ids_json = fetch_json_text(client, &ids_url)
        .await
        .context("Failed to fetch HN story ID list")?;

    let all_ids: Vec<u64> =
        serde_json::from_str(&ids_json).context("Failed to parse HN story ID list")?;

    // Step 2: fetch each story concurrently (capped at FRONT_PAGE_STORY_COUNT).
    let ids: Vec<u64> = all_ids.into_iter().take(FRONT_PAGE_STORY_COUNT).collect();

    // At most MAX_CONCURRENT_POLLS in flight: each request opens a connection,
    // and the answers keep the order of the IDs.
    let texts: Vec<Result<String>> = futures::stream::iter(&ids)
        .map(|id| {
            let item_url = format!("{HN_FIREBASE_BASE}/item/{id}.json");
            async move { fetch_json_text(client, &item_url).await }
        })
        .buffered(crate::watch::poller::MAX_CONCURRENT_POLLS)
        .collect()
        .await;
    let mut stories: Vec<HNFirebaseItem> = Vec::with_capacity(ids.len());
    for fetched in texts {
        let Ok(text) = fetched else {
            continue;
        };
        if let Ok(item) = serde_json::from_str::<HNFirebaseItem>(&text) {
            stories.push(item);
        }
    }

    let markdown = format_front_page_markdown(list_name, &stories);
    let title = list_heading(list_name);

    let metadata = SiteMetadata {
        author: None,
        title: Some(title.to_string()),
        published: None,
        platform: "Hacker News".to_string(),
        canonical_url: canonical_url.to_string(),
        media_urls: vec![],
        engagement: None,
    };

    Ok(SiteContent { markdown, metadata })
}

/// The text of a successful, complete answer from the checked request path
/// (an error status or a body cut at the size cap is an error).
async fn fetch_json_text(client: &AcceleratedClient, url: &str) -> Result<String> {
    let reply = client
        .get_checked(url, reqwest::header::HeaderMap::new())
        .await?;
    anyhow::ensure!(
        reply.status.is_success(),
        "HTTP error {} from the Hacker News API",
        reply.status
    );
    if let Some(note) = reply.cap_note() {
        anyhow::bail!("the Hacker News API gave an incomplete answer: {note}");
    }
    Ok(reply.text_lossy())
}

/// Map a Firebase list name to its human-readable heading.
fn list_heading(list_name: &str) -> &'static str {
    match list_name {
        "newstories" => "Hacker News: Newest",
        "beststories" => "Hacker News: Best",
        "askstories" => "Hacker News: Ask HN",
        "showstories" => "Hacker News: Show HN",
        _ => "Hacker News: Top Stories",
    }
}

/// Format a front-page listing as a numbered markdown list.
fn format_front_page_markdown(list_name: &str, stories: &[HNFirebaseItem]) -> String {
    let heading = list_heading(list_name);

    let mut md = format!("## {heading}\n\n");

    for (i, story) in stories.iter().enumerate() {
        let title = story.title.as_deref().unwrap_or("(untitled)");
        let points = story.score.unwrap_or(0);
        let comments = story.descendants.unwrap_or(0);

        let domain = story
            .url
            .as_deref()
            .and_then(|u| u.split('/').nth(2))
            .unwrap_or_default();

        let domain_suffix = if domain.is_empty() {
            String::new()
        } else {
            format!(" — {domain}")
        };

        let _ = writeln!(
            md,
            "{}. **{}** ({} points, {} comments){}",
            i + 1,
            title,
            format_number_compact(points),
            format_number_compact(comments),
            domain_suffix,
        );
    }

    md
}

// ============================================================================
// Hacker News API Response Types
// ============================================================================

/// Minimal Firebase item shape used for front-page listings.
#[derive(Debug, Deserialize)]
struct HNFirebaseItem {
    title: Option<String>,
    url: Option<String>,
    score: Option<u64>,
    descendants: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- matches() tests -------------------------------------------------------

    #[test]
    fn does_not_match_hn_item_urls() {
        // Item pages are handled by the hackernews-item TOML rule.
        let provider = HackerNewsProvider;
        assert!(!provider.matches("https://news.ycombinator.com/item?id=38471822"));
        assert!(!provider.matches("https://NEWS.YCOMBINATOR.COM/ITEM?ID=999"));
    }

    #[test]
    fn matches_hn_front_page_root() {
        let provider = HackerNewsProvider;
        assert!(provider.matches("https://news.ycombinator.com/"));
        assert!(provider.matches("https://news.ycombinator.com"));
        assert!(provider.matches("https://news.ycombinator.com/news"));
    }

    #[test]
    fn matches_hn_front_page_listing_paths() {
        let provider = HackerNewsProvider;
        assert!(provider.matches("https://news.ycombinator.com/newest"));
        assert!(provider.matches("https://news.ycombinator.com/best"));
        assert!(provider.matches("https://news.ycombinator.com/ask"));
        assert!(provider.matches("https://news.ycombinator.com/show"));
        assert!(provider.matches("https://news.ycombinator.com/front"));
    }

    #[test]
    fn does_not_match_non_hn_urls() {
        let provider = HackerNewsProvider;
        assert!(!provider.matches("https://youtube.com/watch?v=abc"));
        assert!(!provider.matches("https://example.com/news"));
    }

    #[test]
    fn does_not_match_other_hosts_that_contain_the_hn_host() {
        let provider = HackerNewsProvider;
        for url in [
            "https://news.ycombinator.com.evil.example/",
            "https://evil.example/news.ycombinator.com",
            "https://evil.example/?u=news.ycombinator.com/newest",
            "https://notnews.ycombinator.com/best",
        ] {
            assert!(!provider.matches(url), "{url}");
        }
    }

    // ---- front_page_list_type() tests ------------------------------------------

    #[test]
    fn front_page_list_type_maps_root_to_topstories() {
        assert_eq!(
            front_page_list_type("https://news.ycombinator.com"),
            Some("topstories")
        );
        assert_eq!(
            front_page_list_type("https://news.ycombinator.com/"),
            Some("topstories")
        );
        assert_eq!(
            front_page_list_type("https://news.ycombinator.com/news"),
            Some("topstories")
        );
        assert_eq!(
            front_page_list_type("https://news.ycombinator.com/front"),
            Some("topstories")
        );
    }

    #[test]
    fn front_page_list_type_maps_listing_paths() {
        assert_eq!(
            front_page_list_type("https://news.ycombinator.com/newest"),
            Some("newstories")
        );
        assert_eq!(
            front_page_list_type("https://news.ycombinator.com/best"),
            Some("beststories")
        );
        assert_eq!(
            front_page_list_type("https://news.ycombinator.com/ask"),
            Some("askstories")
        );
        assert_eq!(
            front_page_list_type("https://news.ycombinator.com/show"),
            Some("showstories")
        );
    }

    #[test]
    fn front_page_list_type_returns_none_for_item_urls() {
        assert_eq!(
            front_page_list_type("https://news.ycombinator.com/item"),
            None
        );
    }

    // ---- format helpers --------------------------------------------------------

    #[test]
    fn format_front_page_markdown_produces_numbered_list() {
        let stories = vec![
            HNFirebaseItem {
                title: Some("Rust 2024 Edition".to_string()),
                url: Some("https://blog.rust-lang.org/rust-2024".to_string()),
                score: Some(350),
                descendants: Some(42),
            },
            HNFirebaseItem {
                title: Some("Ask HN: Best books 2024".to_string()),
                url: None,
                score: Some(120),
                descendants: Some(87),
            },
        ];

        let md = format_front_page_markdown("topstories", &stories);

        assert!(md.contains("## Hacker News: Top Stories"));
        assert!(md.contains("1. **Rust 2024 Edition**"));
        assert!(md.contains("350 points"));
        assert!(md.contains("42 comments"));
        assert!(md.contains("blog.rust-lang.org"));
        assert!(md.contains("2. **Ask HN: Best books 2024**"));
    }

    #[test]
    fn format_front_page_markdown_uses_list_name_for_heading() {
        let md = format_front_page_markdown("newstories", &[]);
        assert!(md.contains("## Hacker News: Newest"));

        let md = format_front_page_markdown("beststories", &[]);
        assert!(md.contains("## Hacker News: Best"));

        let md = format_front_page_markdown("askstories", &[]);
        assert!(md.contains("## Hacker News: Ask HN"));

        let md = format_front_page_markdown("showstories", &[]);
        assert!(md.contains("## Hacker News: Show HN"));
    }

    #[test]
    fn format_number_compact_uses_k_suffix() {
        assert_eq!(format_number_compact(1_500), "1.5K");
        assert_eq!(format_number_compact(8_800), "8.8K");
        assert_eq!(format_number_compact(999), "999");
    }

    #[test]
    fn format_number_compact_uses_m_suffix() {
        assert_eq!(format_number_compact(1_000_000), "1.0M");
        assert_eq!(format_number_compact(3_800_000), "3.8M");
    }

    /// The front page's story-ID list is not sent to the proxy when its host
    /// is denied (MIK-11415 PROXY.2, change 1). RED before the move: a raw
    /// client on a proxy route checks no first URL, so the proxy sees a
    /// `CONNECT`.
    #[tokio::test]
    async fn a_denied_firebase_host_is_never_sent_to_the_proxy() {
        crate::ssrf::test_lookup::register(
            "hacker-news.firebaseio.com",
            std::time::Duration::ZERO,
            vec![std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 5))],
        );
        let proxy = crate::test_proxy::serve(|_, _| crate::test_proxy::bad_gateway());
        let client = AcceleratedClient::new_guarded(
            crate::ssrf::SsrfPolicy::deny_all(),
            crate::http_client::Redirects::Follow,
            &crate::http_client::Route::Proxy(proxy.url.clone()),
        )
        .expect("guarded client");
        let result = HackerNewsProvider
            .extract("https://news.ycombinator.com/", &client, None, None)
            .await;
        assert!(result.is_err());
        assert!(
            proxy.seen().is_empty(),
            "the proxy was sent: {:?}",
            proxy.seen()
        );
    }
}
