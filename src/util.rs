// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Shared internal utility helpers for CLI and MCP surfaces.

use crate::http_client::SafeFetchResponse;
use crate::{AcceleratedClient, CookieSource};

/// Extract the host/domain from a URL, returning an empty string on failure.
#[must_use]
pub fn extract_domain(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .unwrap_or_default()
}

/// A piece of text as one printable line: every whitespace run
/// (line breaks, and the Unicode line and paragraph separators, included)
/// becomes one space, and control characters and bidirectional
/// controls (the Unicode `Bidi_Control` set) are
/// dropped, so the text cannot forge a second line, send a terminal escape or
/// reorder what follows it. The one rule for every notice and link label nab
/// prints or returns about a page (MIK-11459).
///
/// Public only so that nab's own programs (`nab`, `nab-mcp`) can call it; not
/// a stable API.
#[must_use]
pub fn one_clean_line(text: &str) -> String {
    let kept: String = text
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{2028}' | '\u{2029}'
                )
                && !matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Parse `url` and return it only when it is `http(s)` and its host is exactly
/// one of `hosts` (lower-case, no port or userinfo tricks: the parser owns the
/// host). Site routing decides on this, never on a substring of the URL text,
/// so `blog.github.com`, `github.com.evil.example` and
/// `evil.example/github.com/` are all rejected for `["github.com"]`.
pub(crate) fn http_url_on_host(url: &str, hosts: &[&str]) -> Option<url::Url> {
    let parsed = url::Url::parse(url).ok()?;
    let on_host = matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some_and(|host| hosts.contains(&host));
    on_host.then_some(parsed)
}

/// The registered domain (eTLD+1, by Mozilla's public suffix list) of a host
/// name: `old.reddit.com` → `reddit.com`. `None` for an IP address or a
/// name without one (a bare public suffix such as `github.io`).
pub(crate) fn registered_domain(host: &str) -> Option<String> {
    Some(addr::parse_domain_name(host).ok()?.root()?.to_owned())
}

/// Build a `Referer` header value from a URL (scheme + host + `/`).
///
/// Returns `None` if the URL cannot be parsed.
#[must_use]
pub fn build_referer(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .map(|parsed| format!("{}://{}/", parsed.scheme(), parsed.host_str().unwrap_or("")))
}

/// Resolve a cookie header for a known domain from an optional browser name.
///
/// Answers for `https://<domain>/` only: a cookie scoped to another path, or
/// to another scheme, is not in it. Use [`resolve_cookie_header_for_url`] with
/// the URL being requested.
#[deprecated(
    since = "0.15.0",
    note = "answers for https://<domain>/ only; use resolve_cookie_header_for_url \
            with the URL being requested"
)]
#[must_use]
pub fn resolve_cookie_header_for_domain(domain: &str, browser: Option<&str>) -> String {
    resolve_cookie_header_for_url(&format!("https://{domain}/"), browser)
}

/// Resolve the cookie header a browser would send to `url`, from an optional
/// browser name: only the cookies whose domain, path, `Secure` flag and
/// expiry allow it. Empty when there is no browser, no cookie or a bad URL.
///
/// Limit (MIK-11441): the scope rules apply to what the native Chromium reader
/// finds. When the Python fallback supplies the cookies (Firefox, Safari,
/// Chromium where the native reader cannot read the keys), it returns name and
/// value only, so those cookies carry the widest scope until the Python route
/// reports their attributes.
#[must_use]
pub fn resolve_cookie_header_for_url(url: &str, browser: Option<&str>) -> String {
    let Some(browser) = browser else {
        return String::new();
    };
    let Ok(url) = url::Url::parse(url) else {
        return String::new();
    };
    CookieSource::from_browser_name(browser)
        .header_for_url(&url)
        .unwrap_or_default()
}

/// Attempt to recover article content from Next.js content chunks.
///
/// Called when the initial extraction yields thin content on a Next.js page
/// with `__NEXT_DATA__` containing only metadata. Makes up to 3 secondary HTTP
/// requests: webpack runtime, page component, and content chunk.
///
/// Returns `Some(markdown)` on success, `None` if recovery fails.
pub async fn recover_nextjs_chunks(
    client: &AcceleratedClient,
    html: &str,
    page_url: &str,
) -> Option<String> {
    use crate::content::spa_extract;

    if !spa_extract::is_nextjs_metadata_only(html) {
        return None;
    }

    let script_urls = spa_extract::discover_nextjs_content_chunks(html, page_url);
    if script_urls.len() < 2 {
        return None;
    }

    tracing::debug!("Attempting Next.js content chunk recovery");

    // The page names both scripts, so they travel the checked request path.
    let (webpack_js, page_js) = tokio::join!(
        checked_script(client, &script_urls[0]),
        checked_script(client, &script_urls[1]),
    );
    let (webpack_js, page_js) = (webpack_js?, page_js?);

    let origin = url::Url::parse(page_url)
        .ok()
        .map(|parsed| parsed.origin().unicode_serialization())?;

    let slug = url::Url::parse(page_url).ok().and_then(|parsed| {
        parsed
            .path_segments()
            .and_then(|mut segments| segments.next_back().map(String::from))
    });
    let chunk_urls = spa_extract::resolve_content_chunk_urls_for_slug(
        &webpack_js,
        &page_js,
        &origin,
        slug.as_deref(),
    );
    if chunk_urls.is_empty() {
        tracing::debug!("No content chunk URLs resolved from webpack runtime");
        return None;
    }

    for chunk_url in &chunk_urls {
        tracing::debug!("Fetching content chunk: {chunk_url}");
        if let Some(chunk_js) = checked_script(client, chunk_url).await
            && let Some(content) = spa_extract::extract_jsx_text_content(&chunk_js)
        {
            tracing::info!(
                "Recovered {} chars from Next.js content chunk",
                content.len()
            );
            return Some(content);
        }
    }

    None
}

/// The text of a script the page names, asked for on the checked request path
/// (an address the policy refuses is not requested). `None` when the request
/// fails, the answer is not a success, or its body was cut at the size cap.
/// A failed request is logged at debug level with the script's origin and a
/// fixed phrase for the cause ([`script_failure`]), never the error's own text:
/// it can carry a signed address.
async fn checked_script(client: &AcceleratedClient, url: &str) -> Option<String> {
    // Boxed: the checked request's future is several KiB, and the recovery
    // holds two of these at once (`join!`) inside the MCP server's dispatch,
    // whose future would otherwise pass Clippy's large-future limit.
    match Box::pin(client.get_checked(url, reqwest::header::HeaderMap::new())).await {
        Ok(response) => script_text(&response),
        Err(error) => {
            tracing::debug!("{}", script_failure_line(url, &error));
            None
        }
    }
}

/// The log line for a script request that failed: the script's origin and the
/// fixed phrase [`script_failure`], nothing of the error's own text, no path and
/// no query. The one producer of that line, so a test can read it as a string.
fn script_failure_line(url: &str, error: &anyhow::Error) -> String {
    format!(
        "Next.js recovery: the script at {} was not fetched: {}",
        crate::http_client::loggable_url(url),
        script_failure(error)
    )
}

/// A fixed phrase for why a script request failed. A client made by
/// `from_client` is refused on the checked path with a message that names
/// `from_clients`; the phrase says so.
fn script_failure(error: &anyhow::Error) -> &'static str {
    if crate::http_client::is_ssrf_refusal(error) {
        "refused by the address policy"
    } else if error.chain().any(|cause| {
        cause
            .downcast_ref::<crate::http_client::RouteUnknown>()
            .is_some()
    }) {
        "this client cannot take the checked path (build it with from_clients)"
    } else {
        "the request failed"
    }
}

/// The text of a script answer: only a success whose body was read whole.
fn script_text(response: &SafeFetchResponse) -> Option<String> {
    (response.status.is_success() && response.cap_note().is_none()).then(|| response.text_lossy())
}

/// `2026-11-17T11:03:18Z`: whole seconds in UTC, the form nab prints and
/// stores stamps in.
pub const UTC_SECONDS: &[time::format_description::BorrowedFormatItem<'static>] =
    time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z");

/// `t` as [`UTC_SECONDS`], converted to UTC first so the `Z` is true.
#[must_use]
pub fn format_utc_seconds(t: time::OffsetDateTime) -> String {
    t.to_offset(time::UtcOffset::UTC)
        .format(UTC_SECONDS)
        .unwrap_or_default()
}

/// Serde for timestamps stored as RFC 3339 and always read back in UTC, as
/// chrono's `DateTime<Utc>` did, so files written by an older nab still load
/// and a hand-edited offset cannot be printed under a `Z`.
pub mod utc_rfc3339 {
    use serde::{Deserializer, Serializer};
    use time::{OffsetDateTime, UtcOffset};

    /// # Errors
    /// When the instant cannot be written as RFC 3339.
    pub fn serialize<S: Serializer>(t: &OffsetDateTime, s: S) -> Result<S::Ok, S::Error> {
        time::serde::rfc3339::serialize(&t.to_offset(UtcOffset::UTC), s)
    }

    /// # Errors
    /// When the value is not an RFC 3339 timestamp.
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<OffsetDateTime, D::Error> {
        time::serde::rfc3339::deserialize(d).map(|t| t.to_offset(UtcOffset::UTC))
    }

    /// The same for `Option<OffsetDateTime>`.
    pub mod option {
        use serde::{Deserializer, Serializer};
        use time::{OffsetDateTime, UtcOffset};

        /// # Errors
        /// When the instant cannot be written as RFC 3339.
        #[allow(clippy::ref_option)]
        pub fn serialize<S: Serializer>(
            t: &Option<OffsetDateTime>,
            s: S,
        ) -> Result<S::Ok, S::Error> {
            time::serde::rfc3339::option::serialize(&t.map(|t| t.to_offset(UtcOffset::UTC)), s)
        }

        /// # Errors
        /// When the value is neither null nor an RFC 3339 timestamp.
        pub fn deserialize<'de, D: Deserializer<'de>>(
            d: D,
        ) -> Result<Option<OffsetDateTime>, D::Error> {
            time::serde::rfc3339::option::deserialize(d)
                .map(|t| t.map(|t| t.to_offset(UtcOffset::UTC)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_referer, extract_domain, format_utc_seconds, one_clean_line,
        resolve_cookie_header_for_url,
    };

    /// The one case table of the clean-line rule (notices of the CLI and the
    /// MCP server, link labels of `--links`).
    #[test]
    fn a_text_is_one_clean_line_for_every_case_of_the_table() {
        const CASES: [(&str, &str); 10] = [
            ("a\nb", "a b"),
            // Line and paragraph separators are whitespace: spaces, not gaps.
            ("a\u{2028}b", "a b"),
            ("a\u{2029}b", "a b"),
            ("x\u{1b}[31m", "x[31m"),
            ("\u{202E}\u{0007}", ""),
            ("  a \t b  ", "a b"),
            ("a\u{200E}b", "ab"),
            ("a\u{0085}b", "a b"),
            ("two\r\nlines\t here", "two lines here"),
            ("a\u{1b}[31mb\u{202E}c", "a[31mbc"),
        ];
        for (input, expected) in CASES {
            assert_eq!(one_clean_line(input), expected, "input {input:?}");
        }
    }

    #[test]
    fn utc_rfc3339_reads_offsets_as_utc() {
        #[derive(serde::Deserialize, serde::Serialize)]
        struct Saved {
            #[serde(with = "super::utc_rfc3339")]
            at: time::OffsetDateTime,
            #[serde(default, with = "super::utc_rfc3339::option")]
            maybe: Option<time::OffsetDateTime>,
        }
        let saved: Saved = serde_json::from_str(
            r#"{"at":"2026-11-17T13:03:18+02:00","maybe":"2026-11-17T08:03:18-03:00"}"#,
        )
        .unwrap();
        assert_eq!(saved.at.offset(), time::UtcOffset::UTC);
        assert_eq!(format_utc_seconds(saved.at), "2026-11-17T11:03:18Z");
        assert_eq!(
            saved.maybe.map(format_utc_seconds).as_deref(),
            Some("2026-11-17T11:03:18Z")
        );
        let absent: Saved = serde_json::from_str(r#"{"at":"2026-11-17T11:03:18Z"}"#).unwrap();
        assert!(absent.maybe.is_none());
        // chrono stored an empty optional timestamp as null.
        let null: Saved =
            serde_json::from_str(r#"{"at":"2026-11-17T11:03:18Z","maybe":null}"#).unwrap();
        assert!(null.maybe.is_none());
        // Written back in UTC with a Z, whatever offset the value carried.
        let shifted = Saved {
            at: saved.at.to_offset(time::macros::offset!(+2)),
            maybe: None,
        };
        let written = serde_json::to_string(&shifted).unwrap();
        assert_eq!(written, r#"{"at":"2026-11-17T11:03:18Z","maybe":null}"#);
    }

    #[test]
    fn extract_domain_returns_host_or_empty_string() {
        assert_eq!(extract_domain("https://example.com/path"), "example.com");
        assert_eq!(extract_domain("not a url"), "");
    }

    #[test]
    fn http_url_on_host_matches_only_the_listed_hosts() {
        use super::http_url_on_host;
        let hosts = ["github.com", "www.github.com"];
        assert!(http_url_on_host("https://github.com/a/b", &hosts).is_some());
        assert!(http_url_on_host("http://WWW.GITHUB.COM/a/b", &hosts).is_some());
        // The parser owns the authority: a port or userinfo does not change
        // the host, and a trailing-dot host is a different string.
        assert!(http_url_on_host("https://github.com:443/a/b", &hosts).is_some());
        assert!(http_url_on_host("https://user@github.com/a/b", &hosts).is_some());
        assert_eq!(http_url_on_host("https://github.com./a/b", &hosts), None);
        for url in [
            "https://blog.github.com/a/b",
            "https://gist.github.com/a/b",
            "https://notgithub.com/a/b",
            "https://github.com.evil.example/a/b",
            "https://evil.example/github.com/a/b",
            "https://evil.example/?u=https://github.com/a/b",
            "https://github.com@evil.example/a/b",
            "ftp://github.com/a/b",
            "github.com/a/b",
        ] {
            assert_eq!(http_url_on_host(url, &hosts), None, "{url}");
        }
    }

    #[test]
    fn build_referer_preserves_scheme_and_host() {
        assert_eq!(
            build_referer("https://example.com/path?x=1").as_deref(),
            Some("https://example.com/"),
        );
        assert_eq!(build_referer("not a url"), None);
    }

    #[test]
    fn cookie_helpers_return_empty_string_when_browser_is_absent() {
        assert_eq!(
            resolve_cookie_header_for_url("https://example.com/path", None),
            "",
        );
        // A URL that does not parse has no cookies, whatever the browser.
        assert_eq!(
            resolve_cookie_header_for_url("not a url", Some("chrome")),
            ""
        );
    }
}

#[cfg(test)]
#[path = "util_recovery_tests.rs"]
mod recovery_tests;
