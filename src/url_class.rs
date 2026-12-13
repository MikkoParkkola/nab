//! Pure URL classification predicates.
//!
//! These helpers parse and compare URLs with **no** browser, network, or async
//! dependency, so this module is always compiled regardless of the
//! `browser` / `browser-launcher` feature flags. Keeping them here lets the CLI
//! fetch ladder branch on URL shape (e.g. the authed DOM-render short-circuit)
//! without pulling in — or feature-gating against — the browser stack.

use url::Url;

/// Hosts that serve X Articles. `twitter.com` serves the same Articles (it
/// redirects to `x.com`).
const X_ARTICLE_HOSTS: &[&str] = &[
    "x.com",
    "www.x.com",
    "mobile.x.com",
    "twitter.com",
    "www.twitter.com",
    "mobile.twitter.com",
];

/// The parsed URL when `url` is an X (Twitter) long-form **Article** URL:
/// `http(s)`, no userinfo, a host in [`X_ARTICLE_HOSTS`] (any port), and a
/// path that starts `/i/article/<id>` (case-insensitive) where `<id>` is a
/// whole run of ASCII digits. Parsing, not a regex on the text, so a default
/// port (`:443`) or upper-case host is the same URL. Look-alike mirrors
/// (`fxtwitter.com`, `vxtwitter.com`, …) and status / profile / home URLs do
/// not match.
///
/// The `twitter` site rule's article pattern (`site/rules/defaults/twitter.toml`)
/// must agree with this; a test in `provider_tests.rs` keeps them in step.
fn parse_x_article_url(url: &str) -> Option<Url> {
    let parsed = Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !X_ARTICLE_HOSTS.contains(&parsed.host_str()?)
    {
        return None;
    }
    let mut segments = parsed.path_segments()?;
    let is_article = segments.next()?.eq_ignore_ascii_case("i")
        && segments.next()?.eq_ignore_ascii_case("article")
        && segments
            .next()
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()));
    is_article.then_some(parsed)
}

/// Returns `true` when `url` is an X (Twitter) long-form Article URL.
///
/// This predicate keys the authed DOM-render short-circuit in the CLI fetch
/// ladder. It is intentionally **not** feature-gated: it has no browser
/// dependency, so it always compiles and its unit tests run in the default
/// build.
///
/// # Examples
/// ```
/// use nab::url_class::is_x_article_url;
/// assert!(is_x_article_url("https://x.com/i/article/123"));
/// assert!(is_x_article_url("https://www.x.com/i/article/9"));
/// assert!(!is_x_article_url("https://x.com/home"));
/// assert!(!is_x_article_url("https://fxtwitter.com/i/article/1"));
/// ```
#[must_use]
pub fn is_x_article_url(url: &str) -> bool {
    parse_x_article_url(url).is_some()
}

/// The `https://x.com` form of an X Article URL, or `None` when `url` is not
/// one.
///
/// X serves Articles from `x.com`, and the login cookies that matter are
/// `x.com`'s: a `twitter.com` (or `www.`/`mobile.`) article URL redirects
/// there. The authed render looks up cookies for, scopes cookies to and
/// navigates to this URL: always `https`, host `x.com`, default port.
#[must_use]
pub fn canonical_x_article_url(url: &str) -> Option<String> {
    let mut parsed = parse_x_article_url(url)?;
    parsed.set_scheme("https").ok()?;
    parsed.set_host(Some("x.com")).ok()?;
    parsed.set_port(None).ok()?;
    Some(parsed.into())
}

/// Why a plain fetch of an X Article is useless, and what to do. True in every
/// build: the page is filled in after it loads, so only a logged-in render of
/// one article at a time reads it.
pub const X_ARTICLE_REMEDY: &str = "X Articles are filled in by the logged-in page \
     after it loads, so a plain fetch returns an empty shell. Fetch one article at a time \
     with a nab built with the `browser` feature (`cargo install nab --features browser`) \
     and Chrome running with --remote-debugging-port=9222.";

/// Fewest characters of rendered markdown that count as an article body; the
/// same floor as the response classifier's thin-content test.
const X_ARTICLE_MIN_MARKDOWN: usize = 800;

/// One Chrome tab: concurrent callers wait their turn.
#[cfg(feature = "browser")]
static X_ARTICLE_RENDER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Markdown of an X Article read through the user's logged-in browser
/// session, plus the number of session cookies used (never their values).
///
/// `url` must be an X Article URL on any [`X_ARTICLE_HOSTS`] host; it is
/// re-canonicalised to `https://x.com/...` before any cookie is loaded.
/// `cookie_browser` names the browser whose cookies to use (`None`: none).
///
/// # Errors
/// Without the `browser` feature this always fails with the remedy text. With
/// it, it fails when `url` is not an Article, Chrome is not reachable, or the
/// rendered page has no article body.
pub async fn x_article_markdown(
    url: &str,
    cookie_browser: Option<&str>,
) -> anyhow::Result<(String, usize)> {
    x_article_via(url, |canonical| async move {
        render_x_article(&canonical, cookie_browser).await
    })
    .await
}

/// The route around any render: canonical URL in, article body out. The render
/// is a parameter so a test can stand in for Chrome.
async fn x_article_via<F, Fut>(url: &str, render: F) -> anyhow::Result<(String, usize)>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<(String, usize)>>,
{
    let canonical =
        canonical_x_article_url(url).ok_or_else(|| anyhow::anyhow!("not an X Article URL"))?;
    let (markdown, cookie_count) = render(canonical).await?;
    article_body(markdown, cookie_count)
}

#[cfg(not(feature = "browser"))]
#[allow(clippy::unused_async)]
async fn render_x_article(_: &str, _: Option<&str>) -> anyhow::Result<(String, usize)> {
    Err(anyhow::anyhow!(X_ARTICLE_REMEDY))
}

#[cfg(feature = "browser")]
async fn render_x_article(
    canonical: &str,
    cookie_browser: Option<&str>,
) -> anyhow::Result<(String, usize)> {
    let _one_tab = X_ARTICLE_RENDER.lock().await;
    let domain = Url::parse(canonical)?
        .host_str()
        .unwrap_or("x.com")
        .to_owned();
    let flat = match cookie_browser {
        Some(b) => crate::CookieSource::from_browser_name(b)
            .get_cookies(&domain)
            .unwrap_or_default(),
        None => std::collections::HashMap::new(),
    };
    let cookies = crate::browser::cookies_for_host(canonical, &flat);
    let browser = crate::BrowserLogin::connect(None).await.map_err(|e| {
        anyhow::anyhow!("authed DOM render needs Chrome on --remote-debugging-port=9222: {e}")
    })?;
    let markdown = browser.render_with_cookies(canonical, &cookies).await?;
    Ok((markdown, cookies.len()))
}

/// Whether the rendered DOM holds the article, not the logged-out wall.
/// RED stub: accepts anything.
fn check_article_dom(_html: &str) -> anyhow::Result<()> {
    Ok(())
}

/// The rendered markdown when it is a real article body, else an error.
fn article_body(markdown: String, cookie_count: usize) -> anyhow::Result<(String, usize)> {
    if markdown.chars().count() < X_ARTICLE_MIN_MARKDOWN {
        anyhow::bail!(
            "the rendered X Article page has no article body ({cookie_count} session cookie(s) \
             used); log in to x.com in the browser nab reads cookies from, then retry"
        );
    }
    Ok((markdown, cookie_count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dom_check_accepts_a_page_with_the_article_element() {
        let html =
            r#"<main><div data-testid="twitterArticleRichTextView"><p>Body.</p></div></main>"#;
        check_article_dom(html).unwrap();
    }

    #[test]
    fn the_dom_check_refuses_the_login_wall_and_names_the_login() {
        let wall = r#"<main><a data-testid="loginButton" href="/login">Log in</a></main>"#;
        let err = check_article_dom(wall).unwrap_err().to_string();
        assert!(err.contains("log in to x.com"), "{err}");
    }

    #[test]
    fn the_dom_check_refuses_a_page_without_the_article_element() {
        let shell = "<html><body>Something went wrong. Try again.</body></html>";
        assert!(check_article_dom(shell).is_err());
    }

    #[test]
    fn the_login_wall_wins_over_an_article_element() {
        let both = r#"<div data-testid="twitterArticleRichTextView">x</div><a data-testid="loginButton">Log in</a>"#;
        assert!(check_article_dom(both).is_err());
    }

    /// With the browser feature and nothing on Chrome's debug port, the call
    /// fails with the Chrome message and no markdown. A machine that does have
    /// Chrome listening there is skipped, so the test never drives a real tab.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn chrome_absent_fails_with_the_chrome_message() {
        if std::net::TcpStream::connect(("127.0.0.1", 9222)).is_ok() {
            return;
        }
        let err = x_article_markdown("https://x.com/i/article/5", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("needs Chrome on --remote-debugging-port=9222"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_fake_render_gets_the_canonical_url_and_its_body_comes_back() {
        let body = "paragraph ".repeat(200);
        let seen = std::sync::Mutex::new(String::new());
        let fake = |u: String| {
            *seen.lock().unwrap() = u;
            let body = body.clone();
            async move { Ok((body, 4)) }
        };
        let out = x_article_via("http://mobile.twitter.com/i/article/77?s=1", fake)
            .await
            .unwrap();
        assert_eq!(*seen.lock().unwrap(), "https://x.com/i/article/77?s=1");
        assert_eq!(out, (body, 4));
    }

    #[tokio::test]
    async fn a_fake_render_with_only_the_login_shell_is_an_error() {
        let fake = |_: String| async { Ok(("Something went wrong.".to_owned(), 2)) };
        let err = x_article_via("https://x.com/i/article/1", fake)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no article body"), "{err}");
    }

    #[tokio::test]
    async fn a_fake_render_is_never_called_for_a_non_article() {
        let fake = |_: String| async { Err(anyhow::anyhow!("render must not run")) };
        let err = x_article_via("https://x.com/u/status/1", fake)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "not an X Article URL");
    }

    #[test]
    fn thin_render_is_an_error_not_markdown() {
        // GIVEN a rendered page with only the login shell text
        let thin = "Something went wrong. Try again.".to_owned();
        // THEN it is refused, with the cookie count (never values) in the message
        let err = article_body(thin, 3).unwrap_err().to_string();
        assert!(err.contains("no article body") && err.contains("3 session cookie"));
    }

    #[test]
    fn full_render_passes_through_with_its_cookie_count() {
        let body = "word ".repeat(300);
        let (md, n) = article_body(body.clone(), 7).unwrap();
        assert_eq!((md, n), (body, 7));
    }

    #[tokio::test]
    async fn non_article_url_is_refused_before_any_cookie_is_read() {
        let err = x_article_markdown("https://x.com/home", Some("chrome"))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, "not an X Article URL");
    }

    #[test]
    fn x_article_url_matches_apex_host() {
        // GIVEN a canonical X Article URL
        // WHEN the predicate runs
        // THEN it matches
        assert!(is_x_article_url("https://x.com/i/article/123"));
    }

    #[test]
    fn x_article_url_matches_www_subdomain() {
        assert!(is_x_article_url("https://www.x.com/i/article/9"));
    }

    #[test]
    fn x_article_url_matches_mobile_subdomain() {
        assert!(is_x_article_url("https://mobile.x.com/i/article/42"));
    }

    #[test]
    fn x_article_url_is_case_insensitive_on_scheme_and_host() {
        assert!(is_x_article_url("HTTPS://X.COM/i/article/7"));
    }

    #[test]
    fn x_article_url_rejects_status_url() {
        // A status (tweet) URL is not an Article; it must not trigger the
        // expensive authed DOM render.
        assert!(!is_x_article_url("https://x.com/u/status/123"));
    }

    #[test]
    fn x_article_url_rejects_lookalike_mirror_host() {
        // fxtwitter is a third-party mirror, not x.com.
        assert!(!is_x_article_url("https://fxtwitter.com/i/article/1"));
    }

    #[test]
    fn x_article_url_rejects_home_feed() {
        assert!(!is_x_article_url("https://x.com/home"));
    }

    #[test]
    fn x_article_url_rejects_article_path_without_numeric_id() {
        // The id segment must be digits.
        assert!(!is_x_article_url("https://x.com/i/article/abc"));
    }

    #[test]
    fn x_article_url_matches_twitter_com_hosts() {
        // twitter.com serves the same Articles (it redirects to x.com), so its
        // article URLs take the same authed render path.
        assert!(is_x_article_url("https://twitter.com/i/article/1"));
        assert!(is_x_article_url("https://www.twitter.com/i/article/1"));
        assert!(is_x_article_url("https://mobile.twitter.com/i/article/1"));
    }

    #[test]
    fn x_article_url_rejects_twitter_lookalike_hosts() {
        assert!(!is_x_article_url("https://vxtwitter.com/i/article/1"));
        assert!(!is_x_article_url("https://api.fxtwitter.com/i/article/1"));
        assert!(!is_x_article_url(
            "https://evil.test/twitter.com/i/article/1"
        ));
    }

    #[test]
    fn x_article_url_matches_with_an_explicit_port() {
        // `:443` is the default port: the same URL. Any port still names the
        // x.com host.
        assert!(is_x_article_url("https://x.com:443/i/article/123"));
        assert!(is_x_article_url("http://twitter.com:80/i/article/123"));
        assert!(is_x_article_url("https://x.com:8443/i/article/123"));
    }

    #[test]
    fn x_article_url_rejects_non_ascii_digits_and_userinfo() {
        // Arabic-Indic digits are digits to `\d`, not to an Article id.
        assert!(!is_x_article_url("https://x.com/i/article/١٢٣"));
        // A userinfo part hides the real host from a casual reader.
        assert!(!is_x_article_url("https://evil.test@x.com/i/article/1"));
    }

    #[test]
    fn canonical_x_article_url_uses_https_and_the_default_port() {
        assert_eq!(
            canonical_x_article_url("http://twitter.com:80/i/article/1?s=2").as_deref(),
            Some("https://x.com/i/article/1?s=2")
        );
        assert_eq!(
            canonical_x_article_url("https://x.com:443/i/article/1").as_deref(),
            Some("https://x.com/i/article/1")
        );
    }

    #[test]
    fn x_article_url_requires_a_whole_numeric_id() {
        // The id is the whole segment: digits, then the end, `/`, `?` or `#`.
        assert!(!is_x_article_url("https://x.com/i/article/123abc"));
        assert!(!is_x_article_url("https://twitter.com/i/article/1x"));
        assert!(!is_x_article_url("https://x.com/i/article/12.3"));
        assert!(is_x_article_url("https://x.com/i/article/123?s=20"));
        assert!(is_x_article_url("https://x.com/i/article/123#top"));
        assert!(is_x_article_url("https://x.com/i/article/123/"));
    }

    #[test]
    fn canonical_x_article_url_moves_every_article_host_to_x_com() {
        for (url, canonical) in [
            (
                "https://twitter.com/i/article/1?s=20",
                "https://x.com/i/article/1?s=20",
            ),
            (
                "https://www.twitter.com/i/article/1",
                "https://x.com/i/article/1",
            ),
            (
                "https://mobile.twitter.com/i/article/1#a",
                "https://x.com/i/article/1#a",
            ),
            ("https://www.x.com/i/article/1", "https://x.com/i/article/1"),
            ("https://x.com/i/article/1", "https://x.com/i/article/1"),
        ] {
            assert_eq!(
                canonical_x_article_url(url).as_deref(),
                Some(canonical),
                "{url}"
            );
        }
        assert_eq!(canonical_x_article_url("https://x.com/home"), None);
        assert_eq!(
            canonical_x_article_url("https://twitter.com/u/status/1"),
            None
        );
    }
}
