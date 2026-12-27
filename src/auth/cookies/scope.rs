// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Where a browser cookie may be sent (MIK-11441): RFC 6265 domain, path,
//! `Secure` and expiry rules, applied to one destination URL.

use std::collections::HashSet;

use url::Url;

/// Microseconds between 1601-01-01 (Chromium's epoch) and 1970-01-01.
pub(super) const UNIX_EPOCH_IN_CHROMIUM_MICROS: i64 = 11_644_473_600 * 1_000_000;

/// One browser cookie with the attributes that decide where it may go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ScopedCookie {
    pub(super) name: String,
    pub(super) value: String,
    /// Chromium's `host_key`: `.example.com` is a domain cookie, `example.com`
    /// is host-only.
    pub(super) host_key: String,
    pub(super) path: String,
    /// Microseconds since 1601; `0` is a session cookie.
    pub(super) expires_utc: i64,
    pub(super) is_secure: bool,
    pub(super) creation_utc: i64,
    /// Not a scope attribute: an export writes it (`#HttpOnly_` in Netscape).
    pub(super) is_httponly: bool,
    /// Chromium `samesite`: `-1` unspecified, `0` None, `1` Lax, `2` Strict.
    /// Not a scope attribute: the Playwright export writes it.
    pub(super) samesite: i64,
}

/// The current time as a Chromium `expires_utc` value.
pub(super) fn now_utc() -> i64 {
    let since_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_micros());
    i64::try_from(since_unix)
        .unwrap_or(i64::MAX)
        .saturating_add(UNIX_EPOCH_IN_CHROMIUM_MICROS)
}

impl ScopedCookie {
    /// Whether a browser would send this cookie to `url` at time `now`.
    fn matches(&self, url: &Url, now: i64) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let is_ip = matches!(url.host(), Some(url::Host::Ipv4(_) | url::Host::Ipv6(_)));
        host_matches(&self.host_key, host, is_ip)
            && (!self.is_secure || url.scheme() == "https")
            && path_matches(&self.path, url.path())
            && (self.expires_utc == 0 || self.expires_utc > now)
    }
}

/// A domain cookie (`.example.com`) matches the host and its subdomains, never
/// an IP address; a host-only cookie matches its own host exactly.
fn host_matches(host_key: &str, host: &str, is_ip: bool) -> bool {
    match host_key.strip_prefix('.') {
        Some(domain) => !is_ip && (host == domain || host.ends_with(&format!(".{domain}"))),
        None => host == host_key,
    }
}

/// A path as the rules read it: an empty path is the root.
pub(super) fn normalized_path(path: &str) -> &str {
    if path.is_empty() { "/" } else { path }
}

/// RFC 6265 section 5.1.4: the request path is the cookie path, or lies under
/// it at a `/` boundary.
fn path_matches(cookie_path: &str, request_path: &str) -> bool {
    let cookie_path = normalized_path(cookie_path);
    let request_path = normalized_path(request_path);
    request_path == cookie_path
        || (request_path.starts_with(cookie_path)
            && (cookie_path.ends_with('/') || request_path[cookie_path.len()..].starts_with('/')))
}

/// The cookies a browser would send to `url`, in the order it sends them:
/// longest path first, then oldest first. Two cookies of one name both go.
pub(super) fn eligible<'a>(
    cookies: &'a [ScopedCookie],
    url: &Url,
    now: i64,
) -> Vec<&'a ScopedCookie> {
    let mut matching: Vec<&ScopedCookie> = cookies
        .iter()
        .filter(|cookie| cookie.matches(url, now))
        .collect();
    matching.sort_by(|a, b| {
        normalized_path(&b.path)
            .len()
            .cmp(&normalized_path(&a.path).len())
            .then(a.creation_utc.cmp(&b.creation_utc))
    });
    matching
}

/// The `Cookie` header a browser would send to `url` from `cookies`. Empty
/// when nothing matches.
pub(super) fn header_for(cookies: &[ScopedCookie], url: &Url, now: i64) -> String {
    eligible(cookies, url, now)
        .iter()
        .map(|cookie| format!("{}={}", cookie.name, cookie.value))
        .collect::<Vec<_>>()
        .join("; ")
}

/// The browser cookies one redirect chain may carry (MIK-11441 step 2): the
/// rows eligible for the chain's first URL, judged again for every hop, and
/// never again once the server has set or cleared a cookie of that name.
#[derive(Debug, Clone, Default)]
pub(crate) struct BrowserRows {
    rows: Vec<ScopedCookie>,
}

impl BrowserRows {
    /// The rows of `cookies` a browser would send to `first`. Nothing that the
    /// first request would not have carried is kept.
    pub(super) fn for_first_url(cookies: Vec<ScopedCookie>, first: &Url) -> Self {
        let now = now_utc();
        let rows = cookies
            .into_iter()
            .filter(|cookie| cookie.matches(first, now))
            .collect();
        Self { rows }
    }

    /// The `Cookie` header for `url`: the kept rows a browser would send
    /// there, leaving out every name in `touched`. Empty when none.
    pub(crate) fn header_for(&self, url: &Url, touched: &HashSet<String>) -> String {
        let rows: Vec<ScopedCookie> = self
            .rows
            .iter()
            .filter(|cookie| !touched.contains(&cookie.name))
            .cloned()
            .collect();
        header_for(&rows, url, now_utc())
    }

    /// Whether no row is kept.
    pub(crate) fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Rows for a test: `(name, value, host_key, path, secure)`, oldest first.
    #[cfg(test)]
    pub(crate) fn for_test(rows: &[(&str, &str, &str, &str, bool)]) -> Self {
        let rows = rows
            .iter()
            .zip(1_i64..)
            .map(
                |(&(name, value, host_key, path, secure), creation)| ScopedCookie {
                    name: name.into(),
                    value: value.into(),
                    host_key: host_key.into(),
                    path: path.into(),
                    expires_utc: 0,
                    is_secure: secure,
                    creation_utc: creation,
                    is_httponly: false,
                    samesite: -1,
                },
            )
            .collect();
        Self { rows }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 13_000_000_000_000_000;

    fn cookie(host_key: &str, path: &str) -> ScopedCookie {
        ScopedCookie {
            name: "sid".into(),
            value: "v".into(),
            host_key: host_key.into(),
            path: path.into(),
            expires_utc: 0,
            is_secure: false,
            creation_utc: 1,
            is_httponly: false,
            samesite: -1,
        }
    }

    fn sent(cookie: &ScopedCookie, url: &str) -> bool {
        !header_for(std::slice::from_ref(cookie), &url.parse().unwrap(), NOW).is_empty()
    }

    #[test]
    fn a_secure_cookie_goes_over_https_only() {
        let secure = ScopedCookie {
            is_secure: true,
            ..cookie("example.com", "/")
        };
        assert!(sent(&secure, "https://example.com/"));
        assert!(!sent(&secure, "http://example.com/"));
    }

    #[test]
    fn a_path_cookie_goes_under_its_path_at_a_slash_boundary() {
        let scoped = cookie("example.com", "/a");
        assert!(sent(&scoped, "http://example.com/a"));
        assert!(sent(&scoped, "http://example.com/a/b"));
        assert!(!sent(&scoped, "http://example.com/ab"));
        assert!(!sent(&scoped, "http://example.com/b"));
        assert!(sent(
            &cookie("example.com", "/a/"),
            "http://example.com/a/b"
        ));
    }

    #[test]
    fn expiry_is_judged_at_the_given_time() {
        let live = ScopedCookie {
            expires_utc: NOW + 1,
            ..cookie("example.com", "/")
        };
        let gone = ScopedCookie {
            expires_utc: NOW,
            ..cookie("example.com", "/")
        };
        assert!(sent(&live, "http://example.com/"));
        assert!(!sent(&gone, "http://example.com/"));
    }

    #[test]
    fn host_only_and_domain_cookies_differ_on_subdomains() {
        assert!(sent(&cookie("example.com", "/"), "http://example.com/"));
        assert!(!sent(&cookie("example.com", "/"), "http://a.example.com/"));
        assert!(sent(&cookie(".example.com", "/"), "http://a.example.com/"));
        assert!(sent(&cookie(".example.com", "/"), "http://example.com/"));
        assert!(!sent(
            &cookie(".example.com", "/"),
            "http://notexample.com/"
        ));
    }

    #[test]
    fn exotic_hosts_have_stated_results() {
        // An IP matches only a host-only cookie of that exact address.
        assert!(sent(&cookie("192.0.2.1", "/"), "http://192.0.2.1/"));
        assert!(!sent(&cookie(".192.0.2.1", "/"), "http://192.0.2.1/"));
        // The URL parser lowercases the host.
        assert!(sent(&cookie("example.com", "/"), "http://EXAMPLE.com/"));
        // An IDNA host is compared in punycode, as Chromium stores it.
        assert!(sent(
            &cookie("xn--bcher-kva.example", "/"),
            "http://bücher.example/"
        ));
        // A trailing dot is a different host: stricter than some browsers.
        assert!(!sent(&cookie("example.com", "/"), "http://example.com./"));
    }

    #[test]
    fn longest_path_goes_first_then_the_oldest() {
        let mut deep = cookie("example.com", "/a/b");
        deep.value = "deep".into();
        let mut old = cookie("example.com", "/");
        old.value = "old".into();
        let mut new = cookie("example.com", "/");
        new.value = "new".into();
        new.creation_utc = 2;
        let header = header_for(
            &[new, deep, old],
            &"http://example.com/a/b/c".parse().unwrap(),
            NOW,
        );
        assert_eq!(header, "sid=deep; sid=old; sid=new");
    }

    #[test]
    fn the_https_root_gets_secure_root_cookies_and_no_deeper_path() {
        // What the deprecated domain-only readers answer: https://<domain>/.
        let secure = ScopedCookie {
            is_secure: true,
            ..cookie("example.com", "/")
        };
        let deeper = cookie("example.com", "/a");
        let header = header_for(
            &[secure, deeper],
            &"https://example.com/".parse().unwrap(),
            NOW,
        );
        assert_eq!(header, "sid=v");
    }

    #[test]
    fn an_empty_path_orders_as_the_root() {
        let mut empty = cookie("example.com", "");
        empty.value = "first".into();
        let mut root = cookie("example.com", "/");
        root.value = "second".into();
        root.creation_utc = 2;
        let header = header_for(&[root, empty], &"http://example.com/".parse().unwrap(), NOW);
        assert_eq!(header, "sid=first; sid=second");
    }

    #[test]
    fn now_is_after_2020_in_the_chromium_epoch() {
        // 2020-01-01 is 13_222_310_400 seconds after 1601.
        assert!(now_utc() > 13_222_310_400 * 1_000_000);
    }
}
