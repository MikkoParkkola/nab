// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! `LessWrong` / `GreaterWrong` extraction.
//!
//! Canonical `lesswrong.com` posts SSR the author bio into the DOM and stash
//! the article body in a `ForumMagnum` JSON `html` field. `GreaterWrong` is a
//! JavaScript viewer whose static HTML is chrome-only. Both resolve to the
//! markdown API at `/api/post/{slug}` when the path is a post.

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use url::Url;

use super::{SiteContent, SiteMetadata, SiteProvider};
use crate::content::html::html_to_markdown_with_url;
use crate::http_client::AcceleratedClient;

const LESSWRONG_HOST: &str = "www.lesswrong.com";
const LESSWRONG_HOSTS: &[&str] = &["lesswrong.com", "www.lesswrong.com"];
const GREATERWRONG_HOSTS: &[&str] = &["greaterwrong.com", "www.greaterwrong.com"];

/// Provider for `LessWrong` mirror URLs.
pub struct LessWrongProvider;

#[async_trait]
impl SiteProvider for LessWrongProvider {
    fn name(&self) -> &'static str {
        "lesswrong"
    }

    fn matches(&self, url: &str) -> bool {
        is_lesswrong_family_url(url)
    }

    async fn extract(
        &self,
        url: &str,
        client: &AcceleratedClient,
        _cookies: Option<&str>,
        prefetched_html: Option<&[u8]>,
    ) -> Result<SiteContent> {
        let canonical_url = canonical_lesswrong_url(url)?;
        if let Some(bytes) = prefetched_html
            && let Ok(html) = std::str::from_utf8(bytes)
        {
            return Ok(site_content_from_html(html, &canonical_url));
        }

        if let Some(api_url) = lesswrong_markdown_api_url(&canonical_url)? {
            let reply = client
                .get_checked(&api_url, reqwest::header::HeaderMap::new())
                .await
                .with_context(|| format!("failed to fetch LessWrong markdown URL '{api_url}'"))?;
            let markdown = readable_text(&reply, &api_url)?;

            return Ok(site_content_from_markdown(&markdown, &canonical_url));
        }

        let reply = client
            .get_checked(&canonical_url, reqwest::header::HeaderMap::new())
            .await
            .with_context(|| format!("failed to fetch LessWrong URL '{canonical_url}'"))?;
        let html = readable_text(&reply, &canonical_url)?;

        Ok(site_content_from_html(&html, &canonical_url))
    }
}

/// The text of a successful, complete answer: an error status or a body cut
/// at the size cap is an error naming `url`.
fn readable_text(reply: &crate::http_client::SafeFetchResponse, url: &str) -> Result<String> {
    if !reply.status.is_success() {
        bail!("HTTP error for LessWrong URL '{url}': {}", reply.status);
    }
    if let Some(note) = reply.cap_note() {
        bail!("LessWrong URL '{url}' gave an incomplete answer: {note}");
    }
    Ok(reply.text_lossy())
}

fn is_lesswrong_family_url(url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    LESSWRONG_HOSTS.contains(&host.as_str()) || GREATERWRONG_HOSTS.contains(&host.as_str())
}

fn canonical_lesswrong_url(url: &str) -> Result<String> {
    let mut parsed = Url::parse(url).context("invalid LessWrong URL")?;
    let host = parsed
        .host_str()
        .map(str::to_ascii_lowercase)
        .context("LessWrong URL has no host")?;

    if GREATERWRONG_HOSTS.contains(&host.as_str()) || host == "lesswrong.com" {
        parsed
            .set_host(Some(LESSWRONG_HOST))
            .context("failed to rewrite LessWrong host")?;
    } else if host != LESSWRONG_HOST {
        bail!("URL is not a LessWrong family URL");
    }

    parsed.set_fragment(None);

    Ok(parsed.to_string())
}

fn lesswrong_markdown_api_url(canonical_url: &str) -> Result<Option<String>> {
    let parsed = Url::parse(canonical_url).context("invalid LessWrong canonical URL")?;
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|segments| segments.filter(|segment| !segment.is_empty()).collect())
        .unwrap_or_default();

    let Some(slug) = segments
        .as_slice()
        .strip_prefix(&["posts"])
        .and_then(|rest| {
            if rest.len() >= 2 {
                rest.last().copied()
            } else {
                None
            }
        })
    else {
        return Ok(None);
    };

    Ok(Some(format!("https://{LESSWRONG_HOST}/api/post/{slug}")))
}

fn site_content_from_markdown(markdown: &str, canonical_url: &str) -> SiteContent {
    SiteContent {
        markdown: markdown.to_string(),
        metadata: SiteMetadata {
            author: None,
            title: markdown_title(markdown),
            published: None,
            platform: "lesswrong".to_string(),
            canonical_url: canonical_url.to_string(),
            media_urls: Vec::new(),
            engagement: None,
        },
    }
}

fn site_content_from_html(html: &str, canonical_url: &str) -> SiteContent {
    let from_dom = html_to_markdown_with_url(html, Some(canonical_url));
    let markdown = extract_forummagnum_embedded_html(html)
        .map(|embedded| {
            html_to_markdown_with_url(
                &format!("<article>{embedded}</article>"),
                Some(canonical_url),
            )
        })
        .filter(|from_json| from_json.len() > from_dom.len())
        .unwrap_or(from_dom);
    let title = html_heading_title(html).or_else(|| markdown_title(&markdown));

    SiteContent {
        markdown,
        metadata: SiteMetadata {
            author: None,
            title,
            published: None,
            platform: "lesswrong".to_string(),
            canonical_url: canonical_url.to_string(),
            media_urls: Vec::new(),
            engagement: None,
        },
    }
}

fn markdown_title(markdown: &str) -> Option<String> {
    markdown.lines().find_map(|line| {
        line.strip_prefix("# ")
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_string)
    })
}

/// Pull the longest `ForumMagnum` JSON `"html":"..."` payload out of SSR HTML.
fn extract_forummagnum_embedded_html(html: &str) -> Option<String> {
    const MARKER: &str = "\"html\":\"";
    let mut search = html;
    let mut best: Option<String> = None;
    while let Some(idx) = search.find(MARKER) {
        let rest = &search[idx + MARKER.len()..];
        if let Some(value) = parse_json_string_body(rest)
            && value.contains('<')
            && value.len() > best.as_ref().map_or(0, String::len)
        {
            best = Some(value);
        }
        search = &search[idx + MARKER.len()..];
    }
    best
}

fn parse_json_string_body(rest: &str) -> Option<String> {
    let mut encoded = String::from('"');
    let mut chars = rest.chars();
    loop {
        match chars.next()? {
            '"' => {
                encoded.push('"');
                break;
            }
            '\\' => {
                encoded.push('\\');
                encoded.push(chars.next()?);
            }
            c => encoded.push(c),
        }
        if encoded.len() > 2_000_000 {
            return None;
        }
    }
    serde_json::from_str(&encoded).ok()
}

fn html_heading_title(html: &str) -> Option<String> {
    let document = scraper::Html::parse_document(html);
    let selector = scraper::Selector::parse("h1").ok()?;

    document.select(&selector).find_map(|element| {
        let text = element.text().collect::<Vec<_>>().join(" ");
        let title = text.trim();
        if title.is_empty() {
            None
        } else {
            Some(title.to_string())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn matches_lesswrong_family_hosts() {
        let provider = LessWrongProvider;

        assert!(provider.matches("https://greaterwrong.com/posts/abc/title"));
        assert!(provider.matches("https://www.greaterwrong.com/posts/abc/title"));
        assert!(provider.matches("https://www.lesswrong.com/posts/abc/title"));
        assert!(provider.matches("https://lesswrong.com/posts/abc/title"));
        assert!(!provider.matches("https://example.com/posts/abc/title"));
    }

    #[test]
    fn canonicalizes_representative_greaterwrong_urls_to_lesswrong() {
        let cases = [
            (
                "https://www.greaterwrong.com/posts/fewDbvpKMZLgGuWT2/the-world-can-t-keep-up-with-ai-labs",
                "https://www.lesswrong.com/posts/fewDbvpKMZLgGuWT2/the-world-can-t-keep-up-with-ai-labs",
            ),
            (
                "https://greaterwrong.com/posts/abc123/a-post-title",
                "https://www.lesswrong.com/posts/abc123/a-post-title",
            ),
            (
                "http://greaterwrong.com/posts/abc123/a-post-title?compact=1",
                "http://www.lesswrong.com/posts/abc123/a-post-title?compact=1",
            ),
            (
                "https://www.greaterwrong.com/w/ai",
                "https://www.lesswrong.com/w/ai",
            ),
            (
                "https://www.greaterwrong.com/users/lee-aao#comments",
                "https://www.lesswrong.com/users/lee-aao",
            ),
        ];

        for (input, expected) in cases {
            assert_eq!(canonical_lesswrong_url(input).unwrap(), expected);
        }
    }

    #[test]
    fn maps_representative_post_urls_to_lesswrong_markdown_api() {
        let cases = [
            (
                "https://www.lesswrong.com/posts/fewDbvpKMZLgGuWT2/the-world-can-t-keep-up-with-ai-labs",
                "https://www.lesswrong.com/api/post/the-world-can-t-keep-up-with-ai-labs",
            ),
            (
                "https://www.lesswrong.com/posts/abc123/a-post-title",
                "https://www.lesswrong.com/api/post/a-post-title",
            ),
            (
                "http://www.lesswrong.com/posts/abc123/a-post-title?compact=1",
                "https://www.lesswrong.com/api/post/a-post-title",
            ),
            (
                "https://www.lesswrong.com/posts/abc123/a-post-title/",
                "https://www.lesswrong.com/api/post/a-post-title",
            ),
            (
                "https://www.lesswrong.com/posts/abc123/title-with-dashes",
                "https://www.lesswrong.com/api/post/title-with-dashes",
            ),
        ];

        for (input, expected) in cases {
            assert_eq!(
                lesswrong_markdown_api_url(input).unwrap().as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn leaves_non_post_urls_on_html_fallback() {
        assert_eq!(
            lesswrong_markdown_api_url("https://www.lesswrong.com/w/ai")
                .unwrap()
                .as_deref(),
            None
        );
    }

    #[test]
    fn wraps_markdown_api_response_as_site_content() {
        let markdown = r"# The World Can't Keep Up With AI Labs

*   By [Lee.aao](/users/lee-aao)

Late last year a new AI psychosis kicked off. This time it was coding agents.
";

        let content = site_content_from_markdown(
            markdown,
            "https://www.lesswrong.com/posts/fewDbvpKMZLgGuWT2/the-world-can-t-keep-up-with-ai-labs",
        );

        assert!(
            content
                .markdown
                .contains("Late last year a new AI psychosis kicked off")
        );
        assert_eq!(
            content.metadata.title.as_deref(),
            Some("The World Can't Keep Up With AI Labs")
        );
        assert_eq!(
            content.metadata.canonical_url,
            "https://www.lesswrong.com/posts/fewDbvpKMZLgGuWT2/the-world-can-t-keep-up-with-ai-labs"
        );
    }

    #[test]
    fn extracts_article_markdown_from_lesswrong_html() {
        let html = r#"
            <!doctype html>
            <html>
              <head><title>Viewer chrome</title></head>
              <body>
                <nav>Frontpage Tags Library</nav>
                <article>
                  <h1>The World Can't Keep Up With AI Labs</h1>
                  <p>Late last year a new AI psychosis kicked off. This time it was coding agents.</p>
                  <p>Governments and labs are moving at different speeds, which is the core article body.</p>
                </article>
                <section class="comments-node"><p>Comment text should not dominate extraction.</p></section>
              </body>
            </html>
        "#;

        let content = site_content_from_html(
            html,
            "https://www.lesswrong.com/posts/fewDbvpKMZLgGuWT2/the-world-can-t-keep-up-with-ai-labs",
        );

        assert!(
            content
                .markdown
                .contains("The World Can't Keep Up With AI Labs")
        );
        assert!(
            content
                .markdown
                .contains("Late last year a new AI psychosis kicked off")
        );
        assert_eq!(
            content.metadata.title.as_deref(),
            Some("The World Can't Keep Up With AI Labs")
        );
        assert_eq!(content.metadata.platform, "lesswrong");
    }

    #[test]
    fn extracts_article_from_forummagnum_embedded_html_json() {
        let body = "<p>The hidden structures of problems include coordination traps and value lock-in, a 31-item taxonomy that must survive extraction.</p>";
        let encoded = serde_json::to_string(body).unwrap();
        let html = format!(
            r#"
            <html>
              <body>
                <div class="author-bio">Denkenberger has worked on food security for years and this bio is in the DOM.</div>
                <article><p>.</p></article>
                <script type="application/json">{{"html":{encoded},"wordCount":4888}}</script>
              </body>
            </html>
            "#
        );

        let content = site_content_from_html(
            &html,
            "https://www.lesswrong.com/posts/Cisy9STMoFYwboTsy/the-hidden-structures-of-problems",
        );

        assert!(
            content.markdown.contains("31-item taxonomy"),
            "expected JSON body, got: {}",
            content.markdown
        );
        assert!(!content.markdown.contains("Denkenberger"));
    }

    #[test]
    fn canonicalizes_lesswrong_com_to_www() {
        assert_eq!(
            canonical_lesswrong_url(
                "https://lesswrong.com/posts/Cisy9STMoFYwboTsy/the-hidden-structures-of-problems#comments"
            )
            .unwrap(),
            "https://www.lesswrong.com/posts/Cisy9STMoFYwboTsy/the-hidden-structures-of-problems"
        );
    }

    // ---- the HTML read on a proxy route (MIK-11415 PROXY.2, change 1) ------
    //
    // The page host is fixed (`www.lesswrong.com`) and the test lookup is
    // keyed by name, so the three cases take a lock and run one at a time.

    fn public() -> std::net::IpAddr {
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(93, 184, 216, 34))
    }

    fn register_page_host(answer: std::net::IpAddr) {
        crate::ssrf::test_lookup::register("www.lesswrong.com", Duration::ZERO, vec![answer]);
    }

    /// Polls `done` every 5 ms for at most `limit`; says whether it came true.
    fn wait_for(limit: Duration, done: impl Fn() -> bool) -> bool {
        let end = std::time::Instant::now() + limit;
        while !done() {
            if std::time::Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    const PAGE: &str = "http://www.lesswrong.com/tag/rationality";

    /// Serialises the cases: each registers the same page host with its own
    /// answer.
    static PAGE_HOST: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn one_worker_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime")
    }

    #[test]
    fn a_denied_first_html_url_is_never_sent_to_the_proxy() {
        let _one_at_a_time = PAGE_HOST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        a_denied_first_url_is_never_sent(&one_worker_runtime());
    }

    #[test]
    fn a_redirect_to_a_denied_address_is_not_followed_on_a_proxy_route() {
        let _one_at_a_time = PAGE_HOST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        a_redirect_to_a_denied_address_is_not_followed(&one_worker_runtime());
    }

    #[test]
    fn a_slow_redirect_lookup_leaves_the_only_worker_free() {
        let _one_at_a_time = PAGE_HOST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        a_slow_redirect_lookup_leaves_the_worker_free(&one_worker_runtime());
    }

    /// A first URL whose host the policy denies is never sent.
    /// RED before the move: nothing checks it on a proxy route.
    fn a_denied_first_url_is_never_sent(rt: &tokio::runtime::Runtime) {
        register_page_host(std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 5)));
        let proxy = crate::test_proxy::serve(|_, _| crate::test_proxy::bad_gateway());
        let client = proxy.guarded_client();
        let result = rt.block_on(LessWrongProvider.extract(PAGE, &client, None, None));
        assert!(
            proxy.seen().is_empty(),
            "a denied first URL was sent: {:?}",
            proxy.seen()
        );
        let error = result.expect_err("a denied host must not be read");
        assert!(crate::http_client::is_ssrf_refusal(&error), "{error:#}");
    }

    /// A redirect to a denied address is refused, not followed, and the
    /// refusal is an SSRF refusal.
    /// GUARD: the redirect check already held.
    fn a_redirect_to_a_denied_address_is_not_followed(rt: &tokio::runtime::Runtime) {
        register_page_host(public());
        let proxy = crate::test_proxy::serve(|_, _| {
            crate::test_loopback::http_reply("302 Found", "Location: http://10.0.0.9/x\r\n", b"")
        });
        let client = proxy.guarded_client();
        let result = rt.block_on(LessWrongProvider.extract(PAGE, &client, None, None));
        assert_eq!(proxy.seen().len(), 1, "{:?}", proxy.seen());
        let error = result.expect_err("a denied redirect must not be followed");
        assert!(crate::http_client::is_ssrf_refusal(&error), "{error:#}");
    }

    /// A redirect to a name with a slow lookup leaves the runtime's one worker
    /// free: a counter task on that worker keeps counting while the lookup is
    /// held. The proxy, the gate and the watcher run on plain threads, so only
    /// the request could hold the worker.
    /// RED before the move: the redirect callback looks the name up on the
    /// worker, and the counter stands still.
    fn a_slow_redirect_lookup_leaves_the_worker_free(rt: &tokio::runtime::Runtime) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        register_page_host(public());
        let gate = crate::ssrf::test_lookup::register_gated("slow-hop-lw.test", vec![public()]);
        let proxy = crate::test_proxy::serve(|n, _| {
            if n == 0 {
                crate::test_loopback::http_reply(
                    "302 Found",
                    "Location: http://slow-hop-lw.test/x\r\n",
                    b"",
                )
            } else {
                crate::test_loopback::http_reply(
                    "200 OK",
                    "Content-Type: text/html\r\n",
                    b"<html><head><title>second-hop-title</title></head><body><h1>second-hop-title</h1></body></html>",
                )
            }
        });
        let client = Arc::new(proxy.guarded_client());
        let count = Arc::new(AtomicUsize::new(0));
        let counter = {
            let count = Arc::clone(&count);
            rt.spawn(async move {
                loop {
                    count.fetch_add(1, SeqCst);
                    tokio::task::yield_now().await;
                }
            })
        };
        let read = {
            let client = Arc::clone(&client);
            rt.spawn(async move { LessWrongProvider.extract(PAGE, &client, None, None).await })
        };
        let watcher = {
            let (gate, count) = (gate.clone(), Arc::clone(&count));
            std::thread::spawn(move || {
                let reached = wait_for(Duration::from_secs(2), || gate.started());
                let before = count.load(SeqCst);
                let moved = wait_for(Duration::from_millis(500), || count.load(SeqCst) > before);
                let after = count.load(SeqCst);
                // The gate lets go by itself after 3 s; if it did, the count
                // above proves nothing about the lookup.
                let expired = gate.finished();
                gate.release();
                (reached, moved, expired, before, after)
            })
        };
        let read = rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(10), read).await })
            .expect("the read finished")
            .expect("the task ran");
        counter.abort();
        let (reached, moved, expired, before, after) = watcher.join().expect("watcher");
        assert!(reached, "the slow lookup was never reached");
        assert!(
            !expired,
            "the gate let go by itself: the test proves nothing"
        );
        assert!(
            moved,
            "the lookup held the runtime's only worker: count {before} when it began, {after} at release"
        );
        let content = read.expect("the read failed after the lookup ended");
        assert!(
            content.markdown.contains("second-hop-title"),
            "the answer was not the redirect target's: {}",
            content.markdown
        );
        let seen = proxy.seen();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen[0].contains("www.lesswrong.com"), "{seen:?}");
        assert!(seen[1].contains("slow-hop-lw.test"), "{seen:?}");
    }
}
