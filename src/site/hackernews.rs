// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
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
        // TOML rule; this provider handles the front-page
        // lists and a story search on hn.algolia.com.
        front_page_list_type(url).is_some() || search_api_url(url).is_some()
    }

    async fn extract(
        &self,
        url: &str,
        client: &AcceleratedClient,
        _cookies: Option<&str>,
        _prefetched_html: Option<&[u8]>,
    ) -> Result<SiteContent> {
        if let Some(api) = search_api_url(url) {
            return fetch_search(&api, url, client).await;
        }
        let list = front_page_list_type(url).unwrap_or("topstories");
        fetch_front_page(list, url, client).await
    }
}

/// The API request behind a story search on `hn.algolia.com`, with the settings
/// the site itself sends. `None` for a search it would answer differently
/// (comments, a typed date range, `author:` and `points>` in the words): the
/// page itself is fetched then.
fn search_api_url(url: &str) -> Option<String> {
    let parsed = crate::util::http_url_on_host(url, &["hn.algolia.com"])?;
    if !matches!(parsed.path(), "/" | "") {
        return None;
    }
    let (mut query, mut by_date, mut page) = (String::new(), false, 0_u32);
    let (mut words, mut attributes, mut days) = ("prefixNone", None, None);
    for (key, value) in parsed.query_pairs() {
        match (&*key, &*value) {
            ("q" | "query", text) => text.clone_into(&mut query),
            ("sort", order) => by_date = order == "byDate",
            ("page", number) => page = number.parse().ok()?,
            ("prefix", "true") => words = "prefixLast",
            ("storyText", "false" | "none" | "show") => attributes = Some("title,url,author"),
            ("dateRange", "last24h") => days = Some(1),
            ("dateRange", "pastWeek") => days = Some(7),
            ("dateRange", "pastMonth") => days = Some(31),
            ("dateRange", "pastYear") => days = Some(365),
            ("type", "story" | "") | ("dateRange", "all" | "") => {}
            ("type" | "dateRange", _) => return None,
            _ => {}
        }
    }
    let filter = |name: &str| {
        query.match_indices(name).any(|(at, _)| {
            query[at + name.len()..].starts_with(|c: char| matches!(c, '<' | '>' | '=' | '!'))
        })
    };
    if query.trim().is_empty()
        || ["author:", "by:", "story:"]
            .iter()
            .any(|word| query.contains(word))
        || ["points", "comments", "date"].into_iter().any(filter)
    {
        return None;
    }
    let order = if by_date { "search_by_date" } else { "search" };
    let mut api = url::Url::parse(&format!("https://hn.algolia.com/api/v1/{order}")).ok()?;
    let mut pairs = api.query_pairs_mut();
    pairs
        .append_pair("query", &query)
        .append_pair("tags", "story")
        .append_pair("page", &page.to_string())
        .append_pair("hitsPerPage", "30")
        .append_pair("queryType", words);
    if by_date {
        pairs.append_pair("typoTolerance", "min");
    }
    if let Some(attributes) = attributes {
        pairs.append_pair("restrictSearchableAttributes", attributes);
    }
    if let Some(days) = days {
        let since = time::OffsetDateTime::now_utc().unix_timestamp() - days * 86_400;
        pairs.append_pair("numericFilters", &format!("created_at_i>{since}"));
    }
    drop(pairs);
    Some(api.into())
}

async fn fetch_search(
    api: &str,
    canonical_url: &str,
    client: &AcceleratedClient,
) -> Result<SiteContent> {
    let answer: SearchAnswer = serde_json::from_str(&fetch_json_text(client, api).await?)
        .context("Failed to parse the HN search answer")?;
    Ok(SiteContent {
        markdown: format_search_markdown(&answer),
        metadata: SiteMetadata {
            author: None,
            title: Some(format!("Hacker News search: {}", answer.query)),
            published: None,
            platform: "Hacker News".to_string(),
            canonical_url: canonical_url.to_string(),
            media_urls: vec![],
            engagement: None,
        },
    })
}

fn format_search_markdown(answer: &SearchAnswer) -> String {
    let mut md = format!(
        "## Hacker News search: {}\n\n{} stories found, page {} of {}\n\n",
        answer.query,
        answer.found,
        answer.page + 1,
        answer.pages.max(1)
    );
    for (i, story) in answer.hits.iter().enumerate() {
        let discussion = format!("https://news.ycombinator.com/item?id={}", story.id);
        let _ = writeln!(
            md,
            "{}. **{}** ({} points, {} comments, {})\n   {}",
            i + 1,
            story.title.as_deref().unwrap_or("(untitled)"),
            format_number_compact(story.points.unwrap_or(0)),
            format_number_compact(story.comments.unwrap_or(0)),
            story.created_at.get(..10).unwrap_or("undated"),
            story.url.as_deref().unwrap_or(&discussion),
        );
        if story.url.is_some() {
            let _ = writeln!(md, "   {discussion}");
        }
    }
    md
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

    // At most MAX_CONCURRENT_POLLS in flight: each request opens a connection.
    // Each answer is parsed as it arrives, in the order of the IDs; a story
    // that cannot be fetched or read is left out.
    let stories: Vec<HNFirebaseItem> = crate::watch::poller::bounded_in_order(
        ids,
        crate::watch::poller::MAX_CONCURRENT_POLLS,
        |id| async move {
            let item_url = format!("{HN_FIREBASE_BASE}/item/{id}.json");
            let text = fetch_json_text(client, &item_url).await.ok()?;
            serde_json::from_str::<HNFirebaseItem>(&text).ok()
        },
    )
    .filter_map(std::future::ready)
    .collect()
    .await;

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

#[derive(Debug, Deserialize)]
struct SearchAnswer {
    query: String,
    #[serde(rename = "nbHits")]
    found: u64,
    page: u64,
    #[serde(rename = "nbPages")]
    pages: u64,
    hits: Vec<SearchHit>,
}

#[derive(Debug, Deserialize)]
struct SearchHit {
    #[serde(rename = "objectID")]
    id: String,
    title: Option<String>,
    url: Option<String>,
    points: Option<u64>,
    #[serde(rename = "num_comments")]
    comments: Option<u64>,
    #[serde(default)]
    created_at: String,
}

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

    #[test]
    fn a_story_search_asks_the_api() {
        for (url, api) in [
            (
                "https://hn.algolia.com/?q=agent+reach",
                "https://hn.algolia.com/api/v1/search?query=agent+reach&tags=story&page=0&hitsPerPage=30&queryType=prefixNone",
            ),
            (
                "https://hn.algolia.com/?dateRange=all&page=2&prefix=true&query=rust&sort=byDate&type=story",
                "https://hn.algolia.com/api/v1/search_by_date?query=rust&tags=story&page=2&hitsPerPage=30&queryType=prefixLast&typoTolerance=min",
            ),
        ] {
            assert_eq!(search_api_url(url).as_deref(), Some(api));
            assert!(HackerNewsProvider.matches(url));
        }
        for url in [
            "https://hn.algolia.com/",
            "https://hn.algolia.com/?q=rust&type=comment",
            "https://hn.algolia.com/?q=rust&dateRange=custom&dateStart=1&dateEnd=2",
            "https://hn.algolia.com/?q=rust+points%3E100",
            "https://hn.algolia.com/?q=author:pg",
            "https://hn.algolia.com/api/v1/search?query=rust",
        ] {
            assert_eq!(search_api_url(url), None, "{url}");
        }
        let week = "https://hn.algolia.com/?q=dates&dateRange=pastWeek&storyText=false";
        let api = search_api_url(week).unwrap();
        assert!(api.contains("restrictSearchableAttributes=title%2Curl%2Cauthor"));
        assert!(api.contains("numericFilters=created_at_i%3E"), "{api}");
    }

    #[test]
    fn a_search_shows_title_points_comments_and_addresses() {
        let answer: SearchAnswer = serde_json::from_str(
            r#"{"query":"rust","nbHits":2,"page":0,"nbPages":1,"hits":[
                {"objectID":"1","title":"A","url":"https://a.test/x","points":1500,"num_comments":7,"created_at":"2026-01-02T03:04:05Z"},
                {"objectID":"2","title":"Ask HN: B","url":null,"points":null,"num_comments":null,"created_at":"2026-02-03T00:00:00Z"}]}"#,
        )
        .unwrap();
        assert_eq!(
            format_search_markdown(&answer),
            "## Hacker News search: rust\n\n2 stories found, page 1 of 1\n\n\
             1. **A** (1.5K points, 7 comments, 2026-01-02)\n   https://a.test/x\n   https://news.ycombinator.com/item?id=1\n\
             2. **Ask HN: B** (0 points, 0 comments, 2026-02-03)\n   https://news.ycombinator.com/item?id=2\n"
        );
    }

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

    /// A proxy that resolves names itself gets the story-ID request for the
    /// Firebase host; this machine asks its own resolver nothing about it
    /// (MIK-11415 PROXY.15), even when that resolver would answer privately.
    #[tokio::test]
    async fn the_firebase_name_is_left_to_a_resolving_proxy() {
        use std::sync::atomic::Ordering;
        let private: std::net::IpAddr = [10, 0, 0, 5].into();
        let host = "hacker-news.firebaseio.com";
        let asked =
            crate::ssrf::test_lookup::register(host, std::time::Duration::ZERO, vec![private]);
        let proxy = crate::test_proxy::serve(|_, _| crate::test_proxy::bad_gateway());
        let client = proxy.guarded_client();
        let _ = HackerNewsProvider
            .extract("https://news.ycombinator.com/", &client, None, None)
            .await;
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert!(!proxy.seen().is_empty(), "the proxy got no request");
    }
}
