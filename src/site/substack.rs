// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! Substack article extraction.
//!
//! Substack posts ship authored content in a stable `.available-content
//! .body.markup` subtree. The generic HTML path can extract it, but a provider
//! makes Substack posts first-class and keeps post chrome out of the returned
//! markdown before budget/focus post-processing runs.

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use reqwest::header::{COOKIE, HeaderMap, HeaderValue};
use url::Url;

use super::{SiteContent, SiteMetadata, SiteProvider};
use crate::content::readability;
use crate::http_client::AcceleratedClient;
use crate::{SafeFetchConfig, SafeRequestOptions};

/// Provider for Substack post URLs.
pub struct SubstackProvider;

#[async_trait]
impl SiteProvider for SubstackProvider {
    fn name(&self) -> &'static str {
        "substack"
    }

    fn matches(&self, url: &str) -> bool {
        is_substack_post_url(url)
    }

    async fn extract(
        &self,
        url: &str,
        client: &AcceleratedClient,
        cookies: Option<&str>,
        prefetched_html: Option<&[u8]>,
    ) -> Result<SiteContent> {
        let html = match prefetched_html {
            Some(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            None => fetch_html(client, url, cookies).await?,
        };

        site_content_from_html(&html, url)
    }
}

fn is_substack_post_url(url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    let is_substack_host =
        host == "substack.com" || host == "www.substack.com" || host.ends_with(".substack.com");
    if !is_substack_host {
        return false;
    }

    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|segments| segments.filter(|segment| !segment.is_empty()).collect())
        .unwrap_or_default();
    segments.first().is_some_and(|segment| *segment == "p")
        || segments.windows(2).any(|window| window[1] == "p")
}

async fn fetch_html(
    client: &AcceleratedClient,
    url: &str,
    cookies: Option<&str>,
) -> Result<String> {
    let mut headers = HeaderMap::new();
    if let Some(cookie_header) = cookies.filter(|value| !value.trim().is_empty()) {
        headers.insert(
            COOKIE,
            HeaderValue::from_str(cookie_header).context("invalid cookie header for Substack")?,
        );
    }

    let response = client
        .request_safe(
            url,
            SafeRequestOptions {
                headers,
                config: SafeFetchConfig::default(),
                ..SafeRequestOptions::default()
            },
        )
        .await
        .with_context(|| format!("failed to fetch Substack post '{url}'"))?;

    Ok(String::from_utf8_lossy(&response.body).into_owned())
}

/// A browser-challenge interstitial is a sentence or two; a post is hundreds
/// of words. Below this many extracted characters, a page that also carries an
/// active challenge marker is the challenge, not the post.
const INTERSTITIAL_MAX_CHARS: usize = 500;

/// Whether `html` loads an ACTIVE Cloudflare interstitial: a `<script>` whose
/// `src` or body holds the `_cf_chl_opt` settings object, the
/// `/orchestrate/chl_page/` path or a `cf-chl-` name. Only script elements
/// count, never text: a post about Cloudflare may quote all three. The passive
/// `cdn-cgi/challenge-platform/scripts/jsd` script is not a marker either:
/// Substack sits behind Cloudflare, so ordinary posts, login pages and paywall
/// teasers all reference it.
fn has_active_challenge_marker(html: &str) -> bool {
    let Ok(script) = scraper::Selector::parse("script") else {
        return false;
    };
    scraper::Html::parse_document(html)
        .select(&script)
        .any(|element| {
            let src = element.value().attr("src").unwrap_or_default();
            let code = element.text().collect::<String>();
            let loaded = format!("{src}\n{code}").to_ascii_lowercase();
            ["_cf_chl_opt", "/orchestrate/chl_page/", "cf-chl-"]
                .iter()
                .any(|marker| loaded.contains(marker))
        })
}

/// `value` as one single-quoted shell word.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

fn site_content_from_html(html: &str, url: &str) -> Result<SiteContent> {
    let article = readability::extract_article(html, url);
    let markdown = article
        .as_ref()
        .map(readability::article_to_markdown)
        .unwrap_or_default();
    if markdown.chars().count() < INTERSTITIAL_MAX_CHARS && has_active_challenge_marker(html) {
        // The weekly live probe matches this wording (tests/site_readers_live.rs).
        bail!(
            "Substack served a Cloudflare browser challenge instead of the post: \
             retry with `nab fetch --render {}` or with cookies from a \
             browser that already passed it",
            shell_quote(url)
        );
    }
    let article = article.with_context(|| format!("Substack article body not found for {url}"))?;
    let canonical_url = canonicalize_url(url);

    Ok(SiteContent {
        markdown,
        metadata: SiteMetadata {
            author: None,
            title: Some(article.title),
            published: None,
            platform: "Substack".to_string(),
            canonical_url,
            media_urls: Vec::new(),
            engagement: None,
        },
    })
}

fn canonicalize_url(url: &str) -> String {
    Url::parse(url).map_or_else(
        |_| url.to_string(),
        |mut parsed| {
            parsed.set_fragment(None);
            parsed.to_string()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    fn substack_fixture(title: &str, body: &[&str], chrome_repeat: usize) -> String {
        let chrome = "Subscribe Archive Comments Share Recommended ".repeat(chrome_repeat);
        let mut body_html = String::new();
        for paragraph in body {
            let _ = write!(body_html, "<p>{paragraph}</p>");
        }
        format!(
            r#"
            <html>
              <head><title>Chrome title</title></head>
              <body>
                <header>{chrome}</header>
                <article class="typography newsletter-post post">
                  <div class="post-header">
                    <h1 class="post-title published">{title}</h1>
                    <div class="post-ufi">451 likes 90 comments Share</div>
                  </div>
                  <div class="available-content">
                    <div dir="auto" class="body markup">
                      {body_html}
                      <div class="subscription-widget-wrap">
                        <p>Subscribe now for more posts.</p>
                      </div>
                    </div>
                  </div>
                </article>
                <section class="comments">{chrome}</section>
                <footer>{chrome}</footer>
              </body>
            </html>
            "#
        )
    }

    /// The markdown converter escapes `_` (`snake\_case`); compare on the text
    /// a reader sees.
    fn unescaped(markdown: &str) -> String {
        markdown.replace('\\', "")
    }

    fn body_ratio(markdown: &str, body: &[&str]) -> f64 {
        let body_chars: usize = body.iter().map(|part| part.len()).sum();
        #[allow(clippy::cast_precision_loss)]
        {
            body_chars as f64 / markdown.len().max(1) as f64
        }
    }

    #[test]
    fn matches_substack_post_urls_only() {
        let provider = SubstackProvider;

        assert!(provider.matches("https://freddiedeboer.substack.com/p/we-are-still-living"));
        assert!(provider.matches("https://www.substack.com/@writer/p/post-title"));
        assert!(!provider.matches("https://freddiedeboer.substack.com/archive"));
        assert!(!provider.matches("https://example.com/p/not-substack"));
    }

    #[test]
    fn extracts_substack_article_with_body_ratio_above_eighty_percent() {
        let cases = [
            (
                "https://freddiedeboer.substack.com/p/we-are-still-living-in-the-long-boring",
                "We Are Still Living in the Long Boring",
                vec![
                    "This short post opens with a compact argument that still needs to survive extraction intact.",
                    "The point is not the surrounding navigation; the authored paragraph is the payload that agents should receive.",
                    "Even a brief note needs enough original prose to keep the body ratio check meaningful.",
                ],
                120,
            ),
            (
                "https://examplewriter.substack.com/p/a-medium-post",
                "A Medium Post",
                vec![
                    "The first medium-length paragraph lays out context, stakes, and the claim being evaluated.",
                    "The second paragraph adds counterarguments and concrete examples for the reader to inspect.",
                    "The final paragraph closes the loop without needing comments, subscribe widgets, or footer links.",
                ],
                160,
            ),
            (
                "https://policy.substack.com/p/a-long-policy-note",
                "A Long Policy Note",
                vec![
                    "Long-form Substack posts often include enough interface chrome to overwhelm extraction if selectors are too broad.",
                    "The article body should remain the dominant returned markdown even when recommendations and comments are present.",
                    "This paragraph represents the middle of the piece and should not be discarded by the provider.",
                    "The conclusion remains part of the authored body and gives downstream summarizers the final claim.",
                ],
                220,
            ),
            (
                "https://research.substack.com/p/another-long-post",
                "Another Long Post",
                vec![
                    "A representative research essay starts by framing the evidence and defining the central question.",
                    "It then walks through the supporting observations, preserving named concepts and local context.",
                    "A later section may include caveats, but it is still article text and must remain in markdown.",
                    "The extraction should exclude buttons, signup forms, related posts, and comments from the output.",
                ],
                240,
            ),
            (
                "https://letters.substack.com/p/a-brief-letter",
                "A Brief Letter",
                vec![
                    "Brief posts are the hard case because a small amount of chrome can dominate the output quickly.",
                    "The provider keeps only the authored body so the useful text stays above the ratio invariant.",
                    "A final sentence gives the fixture realistic length without adding any interface chrome.",
                ],
                100,
            ),
        ];

        for (url, title, body, chrome_repeat) in cases {
            let html = substack_fixture(title, &body, chrome_repeat);
            let content = site_content_from_html(&html, url).unwrap();

            assert!(content.markdown.contains(title));
            for paragraph in &body {
                assert!(content.markdown.contains(paragraph));
            }
            assert!(!content.markdown.contains("Subscribe now"));
            assert!(!content.markdown.contains("451 likes"));
            assert!(
                body_ratio(&content.markdown, &body) >= 0.80,
                "body ratio too low for {url}: {:.2}\n{}",
                body_ratio(&content.markdown, &body),
                content.markdown
            );
        }
    }

    /// Cloudflare's managed-challenge interstitial, as served to a flagged
    /// client for a Substack post (MIK-11335). The structure is the page the
    /// weekly runner got: the reader's "content" was the `<noscript>` markup
    /// below, as text (nab issue 473).
    const CLOUDFLARE_CHALLENGE: &str = r#"<!DOCTYPE html><html lang="en-US"><head><title>Just a moment...</title><meta http-equiv="Content-Type" content="text/html; charset=UTF-8"><meta http-equiv="X-UA-Compatible" content="IE=Edge"><meta name="robots" content="noindex,nofollow"><meta name="viewport" content="width=device-width,initial-scale=1"><style>*{box-sizing:border-box;margin:0;padding:0}body{display:flex;flex-direction:column;height:100vh;min-height:100vh}.main-content{margin:8rem auto;padding-left:1.5rem;max-width:60rem}</style><meta http-equiv="refresh" content="390"></head><body class="no-js"><div class="main-wrapper" role="main"><div class="main-content"><noscript><div class="h2"><span id="challenge-error-text">Enable JavaScript and cookies to continue</span></div></noscript></div></div><script>(function(){window._cf_chl_opt={cvId:'3',cZone:'astralcodexten.substack.com'};var a=document.createElement('script');a.src='/cdn-cgi/challenge-platform/h/g/orchestrate/chl_page/v1';document.getElementsByTagName('head')[0].appendChild(a);})();</script></body></html>"#;

    #[test]
    fn a_cloudflare_challenge_is_a_named_error_not_post_content() {
        let url = "https://astralcodexten.substack.com/p/still-alive";
        let err = site_content_from_html(CLOUDFLARE_CHALLENGE, url)
            .expect_err("a challenge page is not a post");
        let message = err.to_string();
        assert!(
            message.contains("Cloudflare browser challenge"),
            "{message}"
        );
        assert!(
            message.contains("--render 'https://astralcodexten.substack.com/p/still-alive'"),
            "names the next step with the real, shell-quoted URL: {message}"
        );
    }

    #[test]
    fn the_render_advice_quotes_a_url_for_the_shell() {
        let ampersand = "https://writer.substack.com/p/a-post?a=1&b=2";
        let message = site_content_from_html(CLOUDFLARE_CHALLENGE, ampersand)
            .expect_err("a challenge page is not a post")
            .to_string();
        assert!(
            message.contains(&format!("--render '{ampersand}'")),
            "{message}"
        );
        // A single quote closes, escapes and reopens the quoting.
        let quote = "https://writer.substack.com/p/it's-here";
        let message = site_content_from_html(CLOUDFLARE_CHALLENGE, quote)
            .expect_err("a challenge page is not a post")
            .to_string();
        assert!(
            message.contains(r"--render 'https://writer.substack.com/p/it'\''s-here'"),
            "{message}"
        );
    }

    #[test]
    fn a_short_post_that_quotes_the_challenge_markers_in_its_text_is_not_a_challenge() {
        let url = "https://writer.substack.com/p/what-cf-chl-opt-means";
        let body = [
            "The page sets window._cf_chl_opt, loads /orchestrate/chl_page/ and tags nodes cf-chl-widget.",
        ];
        let html = substack_fixture("What _cf_chl_opt means", &body, 1);
        let content = site_content_from_html(&html, url).expect("prose is not a challenge");
        assert!(
            unescaped(&content.markdown).contains("_cf_chl_opt"),
            "{}",
            content.markdown
        );
    }

    /// Substack pages sit behind Cloudflare, so even a normal page carries the
    /// passive `jsd` script; that script is not a challenge.
    const PASSIVE_CF_SCRIPT: &str =
        r#"<script src="/cdn-cgi/challenge-platform/scripts/jsd/main.js"></script></body>"#;

    #[test]
    fn a_short_post_with_the_passive_cloudflare_script_is_not_a_challenge() {
        let url = "https://writer.substack.com/p/a-two-line-note";
        let body = ["Two short sentences, no more. That is the whole post."];
        let html =
            substack_fixture("A two line note", &body, 1).replace("</body>", PASSIVE_CF_SCRIPT);
        let content = site_content_from_html(&html, url).expect("a short post is still a post");
        assert!(content.markdown.contains(body[0]), "{}", content.markdown);
    }

    #[test]
    fn a_short_paywall_teaser_is_not_a_challenge() {
        let url = "https://writer.substack.com/p/members-only";
        let body = ["This post is for paid subscribers. Subscribe to continue reading."];
        let html = substack_fixture("Members only", &body, 1).replace("</body>", PASSIVE_CF_SCRIPT);
        let content = site_content_from_html(&html, url).expect("a teaser is not a challenge");
        assert!(
            content.markdown.contains("paid subscribers"),
            "{}",
            content.markdown
        );
    }

    #[test]
    fn a_long_post_that_quotes_challenge_wording_is_still_read() {
        let url = "https://writer.substack.com/p/what-a-challenge-page-says";
        let body = [
            "The page said Just a moment... and then Enable JavaScript and cookies to continue, which is what a flagged client sees.",
            "This paragraph and the ones around it make the post far longer than any interstitial, so extraction must keep it whole.",
            "A real post is hundreds of words; an interstitial is a sentence. The reader tells them apart by how little text came back.",
            "Substack sits behind Cloudflare, so even a normal post page references the challenge platform script, as injected below.",
            "A fifth paragraph keeps the extracted markdown comfortably above the five hundred character floor that separates a post from a one-line interstitial.",
            "A post about Cloudflare may even quote the settings object, window._cf_chl_opt, from the page it describes.",
        ];
        // An embedded page script that does carry a marker (say, a captured
        // page pasted into the post's markup): the marker is there, so only the
        // length gate keeps this a post.
        let html = substack_fixture("What a challenge page says", &body, 20).replace(
            "</body>",
            "<script>window._cf_chl_opt={cvId:'3'};</script></body>",
        );
        assert!(has_active_challenge_marker(&html));
        let content = site_content_from_html(&html, url).expect("a real post is not a challenge");
        let text = unescaped(&content.markdown);
        for paragraph in &body {
            assert!(text.contains(paragraph), "{}", content.markdown);
        }
    }
}
