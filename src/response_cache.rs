//! Opt-in response cache (MIK-9960): rules and storage, crate-private.
//!
//! Nothing here is wired to a flag, an MCP parameter or a public function yet;
//! that waits for the operator's answer on the public surface. The cache is
//! only ever consulted when a caller passes a maximum age, and only an
//! anonymous GET may be read from or written to it.

// Unused until the surface is approved and wired.
#![cfg_attr(not(test), allow(dead_code))]

use std::path::PathBuf;

/// Largest page body kept in one entry (bytes of markdown).
pub(crate) const MAX_ENTRY_BYTES: usize = 2 * 1024 * 1024;
/// Total bytes the cache directory may hold before the oldest entries go.
pub(crate) const TOTAL_BUDGET_BYTES: u64 = 64 * 1024 * 1024;
/// No entry is served older than this, whatever the caller's maximum age.
pub(crate) const RETENTION_CEILING_SECS: u64 = 7 * 24 * 60 * 60;

/// What a request carries that makes a stored page unsafe to share.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct RequestContext<'a> {
    /// The cookie header the request would send (empty when none).
    pub cookie_header: &'a str,
    /// A named session, when the caller uses one.
    pub session: Option<&'a str>,
    /// Credentials of any kind (userinfo in the URL, an Authorization header).
    pub has_credentials: bool,
    /// Any request header the caller added.
    pub custom_headers: bool,
    /// A request body, so not a plain GET.
    pub has_body: bool,
    /// A proxy or Tor.
    pub proxied: bool,
}

/// Whether the request is an anonymous plain GET, the only kind the cache may
/// serve or store.
pub(crate) fn is_anonymous_get(ctx: &RequestContext<'_>) -> bool {
    ctx.cookie_header.is_empty()
        && ctx.session.is_none()
        && !ctx.has_credentials
        && !ctx.custom_headers
        && !ctx.has_body
        && !ctx.proxied
}

/// The response facts the cache decides on.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ResponseFacts<'a> {
    pub status: u16,
    /// Response headers as (name, value).
    pub headers: &'a [(String, String)],
    /// The URL after redirects.
    pub final_url: &'a str,
}

/// The file-name-safe key of a request: a hash, never the URL itself. The
/// fragment is dropped (it never reaches the server); the readability flag is
/// part of the key because it changes the extraction.
pub(crate) fn cache_key(url: &str, force_readability: bool) -> String {
    use sha2::{Digest as _, Sha256};
    let url = url.split_once('#').map_or(url, |(before, _)| before);
    let mut hasher = Sha256::new();
    hasher.update(b"nab-response-cache-v1\0");
    hasher.update([u8::from(force_readability)]);
    hasher.update(b"\0");
    hasher.update(url.as_bytes());
    hex::encode(hasher.finalize())
}

/// The `Cache-Control` directives of a response, lower-cased and trimmed.
fn cache_control_directives(headers: &[(String, String)]) -> Vec<String> {
    headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("cache-control"))
        .flat_map(|(_, value)| value.split(','))
        .map(|directive| directive.trim().to_ascii_lowercase())
        .filter(|directive| !directive.is_empty())
        .collect()
}

/// Whether a fetched page may be stored: a final 2xx, non-blank, bounded page
/// the origin did not forbid keeping (no `no-store`, `private` or `no-cache`,
/// no `Set-Cookie`) and whose URL carries no credentials.
pub(crate) fn storable(response: &ResponseFacts<'_>, markdown: &str) -> bool {
    if !(200..300).contains(&response.status)
        || markdown.trim().is_empty()
        || markdown.len() > MAX_ENTRY_BYTES
    {
        return false;
    }
    let credentialed = url::Url::parse(response.final_url).map_or(true, |url| {
        !url.username().is_empty() || url.password().is_some()
    });
    if credentialed {
        return false;
    }
    if response
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
    {
        return false;
    }
    !cache_control_directives(response.headers)
        .iter()
        .any(|d| matches!(d.as_str(), "no-store" | "private" | "no-cache"))
}

/// The `max-age` the origin sent in `Cache-Control`, if any.
pub(crate) fn origin_max_age(headers: &[(String, String)]) -> Option<u64> {
    cache_control_directives(headers)
        .iter()
        .find_map(|d| d.strip_prefix("max-age=")?.trim().parse().ok())
}

/// The age limit that applies: the caller's, capped by the origin's and by the
/// retention ceiling.
pub(crate) fn effective_limit(max_age: u64, origin_max_age: Option<u64>) -> u64 {
    max_age
        .min(origin_max_age.unwrap_or(u64::MAX))
        .min(RETENTION_CEILING_SECS)
}

/// A directory of stored pages (the storage half lands in the next commit).
#[derive(Debug)]
pub(crate) struct DiskCache {
    pub(crate) dir: PathBuf,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    fn page<'a>(status: u16, h: &'a [(String, String)], url: &'a str) -> ResponseFacts<'a> {
        ResponseFacts {
            status,
            headers: h,
            final_url: url,
        }
    }

    #[test]
    fn only_an_anonymous_plain_get_is_eligible() {
        assert!(is_anonymous_get(&RequestContext::default()));
        let carrying = [
            RequestContext {
                cookie_header: "a=1",
                ..Default::default()
            },
            RequestContext {
                session: Some("work"),
                ..Default::default()
            },
            RequestContext {
                has_credentials: true,
                ..Default::default()
            },
            RequestContext {
                custom_headers: true,
                ..Default::default()
            },
            RequestContext {
                has_body: true,
                ..Default::default()
            },
            RequestContext {
                proxied: true,
                ..Default::default()
            },
        ];
        for ctx in carrying {
            assert!(!is_anonymous_get(&ctx), "{ctx:?} must bypass the cache");
        }
    }

    #[test]
    fn the_key_is_a_hash_that_separates_url_and_readability() {
        let key = cache_key("https://x.test/p?a=1", false);
        assert_eq!(key.len(), 64, "{key}");
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()), "{key}");
        assert!(!key.contains("x.test"), "no raw URL in a file name");
        assert_eq!(key, cache_key("https://x.test/p?a=1#section", false));
        assert_ne!(key, cache_key("https://x.test/p?a=1", true));
        assert_ne!(key, cache_key("https://x.test/p?a=2", false));
        assert_ne!(key, cache_key("https://y.test/p?a=1", false));
    }

    #[test]
    fn only_clean_final_2xx_pages_are_storable() {
        let none = headers(&[]);
        assert!(storable(
            &page(200, &none, "https://x.test/p"),
            "# Post\n\nBody."
        ));
        assert!(storable(&page(203, &none, "https://x.test/p"), "text"));
        for status in [100, 301, 304, 401, 403, 404, 429, 500] {
            assert!(
                !storable(&page(status, &none, "https://x.test/p"), "text"),
                "{status}"
            );
        }
        assert!(
            !storable(&page(200, &none, "https://x.test/p"), ""),
            "empty"
        );
        assert!(
            !storable(&page(200, &none, "https://x.test/p"), "  \n"),
            "blank"
        );
        let big = "x".repeat(MAX_ENTRY_BYTES + 1);
        assert!(
            !storable(&page(200, &none, "https://x.test/p"), &big),
            "too large"
        );
        assert!(
            !storable(&page(200, &none, "https://u:p@x.test/p"), "text"),
            "userinfo"
        );
    }

    #[test]
    fn origin_directives_block_storing() {
        let refusing = [
            headers(&[("Cache-Control", "no-store")]),
            headers(&[("cache-control", "public, No-Store")]),
            headers(&[("Cache-Control", "private, max-age=600")]),
            // No revalidation exists, so a response that demands it is not kept.
            headers(&[("Cache-Control", "max-age=60, no-cache")]),
            headers(&[("Set-Cookie", "sid=abc; Path=/")]),
            headers(&[("set-cookie", "a=b")]),
        ];
        for h in &refusing {
            assert!(
                !storable(&page(200, h, "https://x.test/p"), "text"),
                "{h:?}"
            );
        }
        let fine = headers(&[
            ("Cache-Control", "public, max-age=60"),
            ("Content-Type", "text/html"),
        ]);
        assert!(storable(&page(200, &fine, "https://x.test/p"), "text"));
    }

    #[test]
    fn the_origin_max_age_is_read_from_cache_control() {
        assert_eq!(
            origin_max_age(&headers(&[("Cache-Control", "max-age=120")])),
            Some(120)
        );
        assert_eq!(
            origin_max_age(&headers(&[(
                "cache-control",
                "public, MAX-AGE=30, must-revalidate"
            )])),
            Some(30)
        );
        assert_eq!(
            origin_max_age(&headers(&[("Cache-Control", "public")])),
            None
        );
        assert_eq!(
            origin_max_age(&headers(&[("Cache-Control", "max-age=soon")])),
            None
        );
        assert_eq!(origin_max_age(&headers(&[])), None);
    }

    #[test]
    fn the_effective_limit_is_capped_by_origin_and_retention() {
        assert_eq!(effective_limit(300, None), 300);
        assert_eq!(effective_limit(300, Some(60)), 60, "origin is stricter");
        assert_eq!(effective_limit(30, Some(600)), 30, "caller is stricter");
        assert_eq!(effective_limit(0, Some(600)), 0);
        let week = RETENTION_CEILING_SECS;
        assert_eq!(
            effective_limit(week * 10, None),
            week,
            "ceiling beats the caller"
        );
        assert_eq!(effective_limit(u64::MAX, Some(u64::MAX)), week);
    }
}
