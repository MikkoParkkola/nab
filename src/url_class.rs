//! Pure URL classification predicates.
//!
//! These helpers are plain string/regex matching with **no** browser, network,
//! or async dependency, so this module is always compiled regardless of the
//! `browser` / `browser-launcher` feature flags. Keeping them here lets the CLI
//! fetch ladder branch on URL shape (e.g. the authed DOM-render short-circuit)
//! without pulling in — or feature-gating against — the browser stack.

use regex::Regex;
use std::sync::LazyLock;

/// X (Twitter) long-form **Article** URL matcher.
///
/// Matches `https://x.com/i/article/<id>` and `https://twitter.com/i/article/<id>`
/// (twitter.com serves the same Articles), with the `www.`/`mobile.` host
/// variants, case-insensitively. Look-alike mirrors (`fxtwitter.com`,
/// `vxtwitter.com`, …) and ordinary status / profile / home URLs must NOT
/// match, because the authed DOM-render path is expensive and X-specific.
///
/// The `twitter` site rule's article pattern (`site/rules/defaults/twitter.toml`)
/// must agree with this one; a test in `provider_tests.rs` keeps them in step.
///
/// Compiled once. The pattern is a literal we control, so the `expect` cannot
/// fire at runtime.
static X_ARTICLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https?://(?:www\.|mobile\.)?(?:x|twitter)\.com/i/article/\d+(?:[/?#]|$)")
        .expect("static X article URL regex is valid")
});

/// Returns `true` when `url` is an X (Twitter) long-form Article URL.
///
/// This predicate keys the authed DOM-render short-circuit in the CLI fetch
/// ladder. It is intentionally **not** feature-gated: it is pure string
/// matching with no browser dependency, so it always compiles and its unit
/// tests run in the default build.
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
    X_ARTICLE_RE.is_match(url)
}

/// The `x.com` form of an X Article URL, or `None` when `url` is not one.
///
/// X serves Articles from `x.com`, and the login cookies that matter are
/// `x.com`'s: a `twitter.com` (or `www.`/`mobile.`) article URL redirects
/// there. The authed render looks up cookies for, scopes cookies to and
/// navigates to this URL.
#[must_use]
pub fn canonical_x_article_url(url: &str) -> Option<String> {
    if !is_x_article_url(url) {
        return None;
    }
    let mut parsed = url::Url::parse(url).ok()?;
    parsed.set_host(Some("x.com")).ok()?;
    Some(parsed.into())
}

#[cfg(test)]
mod tests {
    use super::*;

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
