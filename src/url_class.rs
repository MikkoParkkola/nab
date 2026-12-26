// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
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

/// What to do about an X Article, in every build: read one article at a time
/// with `nab fetch`. The page is filled in after it loads, so a plain fetch
/// gets an empty shell and only a logged-in render reads it.
#[cfg(feature = "browser")]
pub const X_ARTICLE_REMEDY: &str = "Fetch one article at a time with `nab fetch <url>`: \
     X Articles are filled in by the logged-in page after it loads, so a plain fetch returns \
     an empty shell. Start Chrome with --remote-debugging-port=9222 and log in to x.com in \
     Chrome or Brave, then retry with `--cookies chrome` or `--cookies brave` (the article \
     render reads only their cookies).";

/// What to do about an X Article, in every build: read one article at a time
/// with `nab fetch`. The page is filled in after it loads, so a plain fetch
/// gets an empty shell and only a logged-in render reads it.
#[cfg(not(feature = "browser"))]
pub const X_ARTICLE_REMEDY: &str = "Fetch one article at a time with `nab fetch <url>`: \
     X Articles are filled in by the logged-in page after it loads, so a plain fetch returns \
     an empty shell. Reading one needs a nab built with the `browser` feature \
     (`cargo install nab --features browser`), Chrome started with \
     --remote-debugging-port=9222, and a login to x.com in Chrome or Brave, read with \
     `--cookies chrome` or `--cookies brave`.";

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
) -> anyhow::Result<(crate::render_session::RenderedMarkdown, usize)> {
    x_article_via(url, |canonical| async move {
        render_x_article(&canonical, cookie_browser).await
    })
    .await
}

/// The route around any render: canonical URL in, article markdown out. The
/// render, which returns the rendered DOM, the address the browser ended on and
/// the cookie count, is a parameter so a test can stand in for Chrome. The DOM
/// is checked before conversion.
async fn x_article_via<F, Fut>(
    url: &str,
    render: F,
) -> anyhow::Result<(crate::render_session::RenderedMarkdown, usize)>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<(String, String, usize)>>,
{
    let canonical =
        canonical_x_article_url(url).ok_or_else(|| anyhow::anyhow!("not an X Article URL"))?;
    let (html, final_url, cookie_count) = render(canonical.clone()).await?;
    check_article_dom(&html)?;
    let rendered =
        crate::render_session::dom_to_rendered(&html, &canonical, &final_url, "x_article")?;
    Ok((rendered, cookie_count))
}

#[cfg(not(feature = "browser"))]
#[allow(clippy::unused_async)]
async fn render_x_article(_: &str, _: Option<&str>) -> anyhow::Result<(String, String, usize)> {
    Err(anyhow::anyhow!(X_ARTICLE_REMEDY))
}

#[cfg(feature = "browser")]
async fn render_x_article(
    canonical: &str,
    cookie_browser: Option<&str>,
) -> anyhow::Result<(String, String, usize)> {
    render_x_article_with(
        canonical,
        cookie_browser,
        crate::http_client::proxy_env_var(),
        || crate::BrowserLogin::connect(None),
    )
    .await
}

/// [`render_x_article`] with the proxy variable found in the environment and
/// the way Chrome is reached passed in, so a test sees what the render does
/// when there is no Chrome, whatever the machine has on its debugging port.
#[cfg(feature = "browser")]
async fn render_x_article_with<C, Fut>(
    canonical: &str,
    cookie_browser: Option<&str>,
    proxy_variable: Option<&str>,
    connect: C,
) -> anyhow::Result<(String, String, usize)>
where
    C: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<crate::BrowserLogin>>,
{
    let _one_tab = X_ARTICLE_RENDER.lock().await;
    // Before any cookie is read or Chrome is reached.
    refuse_proxy(proxy_variable)?;
    let domain = Url::parse(canonical)?
        .host_str()
        .unwrap_or("x.com")
        .to_owned();
    let stored = match cookie_browser {
        Some(b) => {
            let source = crate::CookieSource::from_browser_name(b);
            faithful_cookie_store(source)?;
            source
                .get_cookies_rich(&domain)
                .map_err(|e| anyhow::anyhow!("could not read the browser cookie store: {e}"))?
        }
        None => Vec::new(),
    };
    let cookies = crate::browser::cookies_from_store(canonical, &stored);
    let browser = connect().await.map_err(|e| {
        anyhow::anyhow!(
            "authed DOM render needs Chrome on its remote debugging port (NAB_BROWSER_CDP_PORT, \
             default 9222): {e}"
        )
    })?;
    let rendered = browser
        .render_html_with_cookies(canonical, &cookies)
        .await?;
    Ok((rendered.html, rendered.final_url, cookies.len()))
}

/// Whether the browser's cookie store keeps each cookie's own `HttpOnly`, Secure,
/// domain and path, so an import can keep them. Only the Chromium family's
/// store does; the other stores give names and values only.
#[cfg(any(feature = "browser", test))]
fn faithful_cookie_store(source: crate::CookieSource) -> anyhow::Result<()> {
    match source {
        crate::CookieSource::Chrome | crate::CookieSource::Brave => Ok(()),
        crate::CookieSource::Firefox | crate::CookieSource::Safari => anyhow::bail!(
            "An X Article render imports your browser's cookies with their own HttpOnly, Secure, \
             domain and path, and only a Chrome or Brave cookie store keeps them; use one of \
             those browsers for it."
        ),
    }
}

/// Refuse the render when the environment names a proxy: the render is the
/// user's own browser, connecting directly, so a proxy would be dropped
/// silently and the real address exposed.
#[cfg(any(feature = "browser", test))]
fn refuse_proxy(name: Option<&str>) -> anyhow::Result<()> {
    match name {
        Some(name) => anyhow::bail!(
            "An X Article is read with your own browser, which connects directly and cannot \
             honour {name}; fetch it without."
        ),
        None => Ok(()),
    }
}

/// The element X puts around an Article's body text, and the control it shows
/// a logged-out visitor. Observed names, not a contract: the render stays
/// labelled experimental until it has been proven against a live session.
const ARTICLE_BODY_TESTID: &str = "twitterArticleRichTextView";
const LOGIN_WALL_TESTID: &str = "loginButton";
/// Fewest characters of text the article element must hold to count as a body.
const MIN_ARTICLE_TEXT_CHARS: usize = 20;

/// Ok when the rendered DOM holds the article body and no login wall; the
/// error says what to do about it.
fn check_article_dom(html: &str) -> anyhow::Result<()> {
    let doc = scraper::Html::parse_document(html);
    let with_testid = |id: &str| {
        let selector = scraper::Selector::parse(&format!(r#"[data-testid="{id}"]"#))
            .expect("a data-testid selector is valid");
        doc.select(&selector).collect::<Vec<_>>()
    };
    if !with_testid(LOGIN_WALL_TESTID).is_empty() {
        anyhow::bail!(
            "X showed its login wall instead of the article; log in to x.com in Chrome or \
             Brave, then retry with `--cookies chrome` or `--cookies brave`"
        );
    }
    // Readable text only: what a script, style or noscript element holds is
    // code or markup noise, not the article.
    let body_chars: usize = with_testid(ARTICLE_BODY_TESTID)
        .iter()
        .flat_map(|element| element.descendants())
        .filter_map(|node| {
            let text = node.value().as_text()?;
            let hidden = node.ancestors().any(|ancestor| {
                ancestor
                    .value()
                    .as_element()
                    .is_some_and(|e| matches!(e.name(), "script" | "style" | "noscript"))
            });
            (!hidden).then(|| text.trim().chars().count())
        })
        .sum();
    if body_chars < MIN_ARTICLE_TEXT_CHARS {
        anyhow::bail!(
            "the rendered page has no article body; log in to x.com in the browser nab reads \
             cookies from and check the link, then retry"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proxy_in_the_environment_is_refused_by_name() {
        let err = refuse_proxy(Some("HTTPS_PROXY")).unwrap_err().to_string();
        assert!(err.contains("HTTPS_PROXY"), "{err}");
        assert!(err.contains("connects directly"), "{err}");
        refuse_proxy(None).unwrap();
    }

    /// MIK-5688: only a store that keeps each cookie's own attributes is read;
    /// the others give names and values only, which an import would have to
    /// invent attributes for.
    #[test]
    fn only_a_chromium_family_store_is_imported() {
        use crate::CookieSource;
        faithful_cookie_store(CookieSource::Chrome).unwrap();
        faithful_cookie_store(CookieSource::Brave).unwrap();
        for source in [CookieSource::Firefox, CookieSource::Safari] {
            let err = faithful_cookie_store(source).unwrap_err().to_string();
            assert!(err.contains("HttpOnly"), "{err}");
        }
    }

    #[test]
    fn script_and_style_text_is_not_an_article_body() {
        for hidden in [
            "<script>var payload = 'long enough to pass a length check';</script>",
            "<style>.article { color: red; margin: 0 auto; padding: 12px }</style>",
        ] {
            let html = format!(r#"<div data-testid="twitterArticleRichTextView">{hidden}</div>"#);
            let err = check_article_dom(&html).unwrap_err().to_string();
            assert!(err.contains("no article body"), "{err}");
        }
    }

    #[test]
    fn readable_text_next_to_a_script_still_counts() {
        let html = r#"<div data-testid="twitterArticleRichTextView"><script>x()</script><p>The body of the article, long enough.</p></div>"#;
        check_article_dom(html).unwrap();
    }

    #[test]
    fn an_empty_article_element_is_not_an_article() {
        let html = r#"<main><div data-testid="twitterArticleRichTextView"></div></main>"#;
        let err = check_article_dom(html).unwrap_err().to_string();
        assert!(err.contains("no article body"), "{err}");
    }

    #[test]
    fn an_article_element_with_only_whitespace_is_not_an_article() {
        let html = "<div data-testid=\"twitterArticleRichTextView\">  \n <span> </span></div>";
        assert!(check_article_dom(html).is_err());
    }

    #[test]
    fn the_dom_check_accepts_a_page_with_the_article_element() {
        let html = r#"<main><div data-testid="twitterArticleRichTextView"><p>The body of the article, long enough.</p></div></main>"#;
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
        // The article element holds a real body, so only the login wall can
        // be the reason for the refusal.
        let both = r#"<div data-testid="twitterArticleRichTextView"><p>The refund window is thirty days.</p></div><a data-testid="loginButton">Log in</a>"#;
        let err = check_article_dom(both).unwrap_err().to_string();
        assert!(err.contains("login wall"), "{err}");
    }

    /// With the browser feature and no Chrome to reach, the call fails with the
    /// Chrome message and no markdown. The way Chrome is reached is passed in
    /// and fails by itself, so what the machine has on the debugging port, or
    /// in `NAB_BROWSER_CDP_PORT`, cannot change the result.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn chrome_absent_fails_with_the_chrome_message() {
        let err = render_x_article_with("https://x.com/i/article/5", None, None, || async {
            Err(anyhow::anyhow!("connection refused"))
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("needs Chrome"), "{err}");
        assert!(err.contains("NAB_BROWSER_CDP_PORT"), "{err}");
        assert!(err.contains("connection refused"), "{err}");
    }

    const ARTICLE_HTML: &str = r#"<main><h1>Title</h1><div data-testid="twitterArticleRichTextView"><p>The refund window is thirty days.</p></div></main>"#;

    #[tokio::test]
    async fn a_fake_render_gets_the_canonical_url_and_its_markdown_comes_back() {
        let seen = std::sync::Mutex::new(String::new());
        let fake = |u: String| {
            *seen.lock().unwrap() = u;
            async move {
                Ok((
                    ARTICLE_HTML.to_owned(),
                    "https://x.com/i/article/77".to_owned(),
                    4,
                ))
            }
        };
        let (rendered, n) = x_article_via("http://mobile.twitter.com/i/article/77?s=1", fake)
            .await
            .unwrap();
        assert_eq!(*seen.lock().unwrap(), "https://x.com/i/article/77?s=1");
        assert!(
            rendered.markdown.contains("refund window is thirty days"),
            "{}",
            rendered.markdown
        );
        assert_eq!(n, 4);
    }

    /// MIK-8749 AC5.b: the notices of the article's links, and the address the
    /// browser ended on, come back with the markdown. RED before the fix: the
    /// notices are dropped and the requested address stands in for the final.
    #[tokio::test]
    async fn an_article_with_a_lookalike_link_carries_the_notice_and_the_final_address() {
        let html = r#"<main><h1>Title</h1><div data-testid="twitterArticleRichTextView"><p>Sign in to your account at <a href="http://xn--pple-43d.com/login">apple</a> to read the rest of this article.</p></div></main>"#;
        let fake = |_: String| async move {
            Ok((
                html.to_owned(),
                "https://x.com/i/article/77?moved=1".to_owned(),
                1,
            ))
        };
        let (rendered, _) = x_article_via("https://x.com/i/article/77", fake)
            .await
            .unwrap();
        assert_eq!(rendered.notices.len(), 1, "{:?}", rendered.notices);
        assert!(
            rendered.notices[0].contains("apple.com"),
            "{:?}",
            rendered.notices
        );
        assert_eq!(rendered.final_url, "https://x.com/i/article/77?moved=1");
    }

    /// An article whose links are ordinary has no notice (a guard).
    #[tokio::test]
    async fn an_article_with_ordinary_links_carries_no_notice() {
        let fake = |_: String| async move {
            Ok((
                ARTICLE_HTML.to_owned(),
                "https://x.com/i/article/77".to_owned(),
                1,
            ))
        };
        let (rendered, _) = x_article_via("https://x.com/i/article/77", fake)
            .await
            .unwrap();
        assert_eq!(rendered.notices, Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_fake_render_that_is_the_login_wall_is_an_error() {
        let wall = r#"<a data-testid="loginButton">Log in</a>"#;
        let fake = |_: String| async move {
            Ok((wall.to_owned(), "https://x.com/i/article/1".to_owned(), 2))
        };
        let err = x_article_via("https://x.com/i/article/1", fake)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("log in to x.com"), "{err}");
    }

    #[tokio::test]
    async fn a_fake_render_is_never_called_for_a_non_article() {
        let fake = |_: String| async { Err(anyhow::anyhow!("render must not run")) };
        let err = x_article_via("https://x.com/u/status/1", fake)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "not an X Article URL");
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
