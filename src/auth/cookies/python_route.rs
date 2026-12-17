// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! The Python route (`browser_cookie3`): the script, its records and their
//! mapping to scoped cookies (MIK-11441 step 1b-1). Fail closed: a record whose
//! scope cannot be established is dropped, and an unknown flag reads as the
//! stricter value.

use serde::Deserialize;

use super::scope::ScopedCookie;

/// Seconds between 1601-01-01 and 1970-01-01.
const UNIX_EPOCH_IN_CHROMIUM_SECS: f64 = 11_644_473_600.0;

/// The script's text; `{BROWSER}` and `{DOMAINS}` are filled in. It prints a
/// JSON list of records, or an object with an `__error__` key on failure.
pub(super) const SCRIPT: &str = r#"
import json
try:
    import browser_cookie3 as bc
    cj = bc.{BROWSER}()
    request_domains = {DOMAINS}

    def matches_single_cookie_domain(cookie_domain, request_domain):
        if cookie_domain.startswith('.'):
            parent = cookie_domain[1:]
            return request_domain == parent or request_domain.endswith('.' + parent)
        return cookie_domain == request_domain

    def matches_cookie_domain(cookie_domain, request_domains):
        return any(matches_single_cookie_domain(cookie_domain, d) for d in request_domains)

    records = []
    for c in cj:
        if not matches_cookie_domain(c.domain, request_domains):
            continue
        records.append({
            "name": c.name, "value": c.value, "domain": c.domain, "path": c.path,
            "secure": bool(c.secure),
            "http_only": bool(c.has_nonstandard_attr("HttpOnly")),
            "expires": c.expires,
            "domain_specified": bool(c.domain_specified),
            "domain_initial_dot": bool(c.domain_initial_dot),
            "path_specified": bool(c.path_specified),
        })
    print(json.dumps(records))
except Exception as e:
    print(json.dumps({"__error__": str(e)}))
"#;

/// One cookie as the script prints it. Every field but the name may be absent.
#[derive(Debug, Deserialize)]
pub(super) struct PythonCookie {
    name: String,
    value: Option<String>,
    domain: Option<String>,
    path: Option<String>,
    secure: Option<bool>,
    expires: Option<f64>,
    domain_specified: Option<bool>,
    domain_initial_dot: Option<bool>,
    path_specified: Option<bool>,
}

/// Parse the script's output; anything but a list of records (an error object,
/// text that is no JSON) reads as no cookies.
pub(super) fn parse_records(stdout: &str) -> Vec<PythonCookie> {
    serde_json::from_str(stdout).unwrap_or_default()
}

impl PythonCookie {
    /// The scoped cookie for this record, or `None` when its scope cannot be
    /// established. `order` breaks ties between equal paths (source order).
    ///
    /// A domain cookie is one with both `domain_specified` and
    /// `domain_initial_dot`; no signal means exact host only. The path counts
    /// only when `path_specified` and it starts with `/`. A missing `secure`
    /// reads as true. `expires` of `None` or `0` is a session cookie; a number
    /// is Unix seconds.
    pub(super) fn into_scoped(self, order: i64) -> Option<ScopedCookie> {
        let domain = self.domain.filter(|domain| !domain.is_empty())?;
        let path = self
            .path
            .filter(|path| self.path_specified == Some(true) && path.starts_with('/'))?;
        let is_domain_cookie =
            self.domain_specified == Some(true) && self.domain_initial_dot == Some(true);
        let bare = domain.trim_start_matches('.');
        let host_key = if is_domain_cookie {
            format!(".{bare}")
        } else {
            bare.to_owned()
        };
        Some(ScopedCookie {
            name: self.name,
            value: self.value.unwrap_or_default(),
            host_key,
            path,
            expires_utc: expiry_to_chromium(self.expires)?,
            is_secure: self.secure.unwrap_or(true),
            creation_utc: order,
        })
    }
}

/// Unix seconds to Chromium microseconds since 1601; `None` or `0` is a session
/// cookie (`0`). A negative or non-finite number cannot be read: `None`.
fn expiry_to_chromium(expires: Option<f64>) -> Option<i64> {
    let secs = expires.unwrap_or(0.0);
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    if secs == 0.0 {
        return Some(0);
    }
    let micros = (secs + UNIX_EPOCH_IN_CHROMIUM_SECS) * 1_000_000.0;
    // A value past the range saturates: an absurdly distant expiry stays valid.
    Some(if micros >= i64::MAX as f64 {
        i64::MAX
    } else {
        micros as i64
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(json: &str) -> Option<ScopedCookie> {
        parse_records(&format!("[{json}]")).pop()?.into_scoped(7)
    }

    const BASE: &str =
        r#""name":"n","value":"v","domain":"example.com","path":"/","path_specified":true"#;

    #[test]
    fn host_only_unless_both_domain_flags_are_true() {
        let host_only = |extra: &str| record(&format!("{{{BASE}{extra}}}")).unwrap().host_key;
        assert_eq!(host_only(""), "example.com");
        assert_eq!(host_only(r#","domain_specified":true"#), "example.com");
        assert_eq!(host_only(r#","domain_initial_dot":true"#), "example.com");
        assert_eq!(
            host_only(r#","domain_specified":true,"domain_initial_dot":true"#),
            ".example.com"
        );
    }

    #[test]
    fn an_unusable_path_or_domain_drops_the_cookie() {
        assert!(record(r#"{"name":"n","domain":"example.com","path":"/"}"#).is_none());
        assert!(
            record(r#"{"name":"n","domain":"example.com","path":"a","path_specified":true}"#)
                .is_none()
        );
        assert!(record(r#"{"name":"n","path":"/","path_specified":true}"#).is_none());
        assert!(record(r#"{"name":"n","domain":"","path":"/","path_specified":true}"#).is_none());
    }

    #[test]
    fn an_absent_secure_flag_reads_as_secure() {
        assert!(record(&format!("{{{BASE}}}")).unwrap().is_secure);
        assert!(
            !record(&format!(r#"{{{BASE},"secure":false}}"#))
                .unwrap()
                .is_secure
        );
    }

    #[test]
    fn expiry_boundaries() {
        let expires = |value: &str| record(&format!(r#"{{{BASE},"expires":{value}}}"#));
        assert_eq!(expires("null").unwrap().expires_utc, 0);
        assert_eq!(expires("0").unwrap().expires_utc, 0);
        assert!(expires("-1").is_none());
        // 1 s after 1970-01-01 in Chromium microseconds.
        assert_eq!(
            expires("1").unwrap().expires_utc,
            11_644_473_601 * 1_000_000
        );
        assert_eq!(expires("1e300").unwrap().expires_utc, i64::MAX);
    }

    #[test]
    fn an_error_object_or_text_is_no_cookies() {
        assert!(parse_records(r#"{"__error__":"no module"}"#).is_empty());
        assert!(parse_records("not json").is_empty());
    }
}
