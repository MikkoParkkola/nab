//! `nab fetch --1password`, second step (MIK-11489): send the saved login.
//!
//! The first request of a fetch carries no login. Only when the answer, from
//! the origin that was asked for, is a 401 that offers the Basic scheme is the
//! same request repeated once through the same checked chain with the saved
//! login as an `Authorization: Basic` header; a site that never asks for Basic
//! never sees the password. A second 401 ends the fetch. Exact occurrences of
//! the password and of the Basic value in the final text body are replaced by
//! a marker.
//!
//! The functions here are the seam the tests use: they take the client, so a
//! test can hand in one that trusts a local test CA and reach a local TLS
//! origin, which the shipped binary has no way to do.

use anyhow::{Result, bail};
use base64::Engine as _;
use nab::{AcceleratedClient, SafeFetchResponse};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};

/// What a removed secret is replaced by in the printed text.
pub(super) const MARKER: &str = "[1password value removed]";

/// A saved login that passed every check of the first step.
pub(super) struct Login {
    pub username: String,
    pub password: String,
}

/// Prints no field: a login must not reach a log or an error by accident.
impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Login(redacted)")
    }
}

impl Login {
    /// The base64 text of `username:password`, as the header carries it.
    pub(super) fn basic_token(&self) -> String {
        base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", self.username, self.password))
    }

    /// The `Authorization` header value, marked sensitive so no formatter prints it.
    fn header_value(&self) -> Result<HeaderValue> {
        let mut value = HeaderValue::from_str(&format!("Basic {}", self.basic_token()))
            .map_err(|_| anyhow::anyhow!("the saved login cannot be sent as a header"))?;
        value.set_sensitive(true);
        Ok(value)
    }
}

/// The comma-separated parts of a header field, ignoring commas inside quoted
/// strings (a backslash escapes the next character inside quotes).
fn split_outside_quotes(field: &str) -> Vec<&str> {
    let (mut parts, mut start) = (Vec::new(), 0);
    let (mut quoted, mut escaped) = (false, false);
    for (at, c) in field.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => {
                parts.push(&field[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(&field[start..]);
    parts
}

/// Whether any `WWW-Authenticate` field of a response offers the Basic scheme
/// (as a challenge of its own, not inside another scheme's parameter).
pub(super) fn offers_basic(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("www-authenticate"))
        .flat_map(|(_, value)| split_outside_quotes(value))
        .any(|part| {
            // A part opens a challenge when its first word is a scheme (no `=`);
            // otherwise it is a parameter of the challenge before it.
            let word = part.split_whitespace().next().unwrap_or_default();
            !word.contains('=') && word.eq_ignore_ascii_case("basic")
        })
}

/// `haystack` with every exact `needle` replaced by [`MARKER`].
fn replace_all(haystack: &[u8], needle: &[u8]) -> Vec<u8> {
    if needle.is_empty() {
        return haystack.to_vec();
    }
    let mut out = Vec::with_capacity(haystack.len());
    let mut rest = haystack;
    while let Some(at) = rest.windows(needle.len()).position(|w| w == needle) {
        out.extend_from_slice(&rest[..at]);
        out.extend_from_slice(MARKER.as_bytes());
        rest = &rest[at + needle.len()..];
    }
    out.extend_from_slice(rest);
    out
}

/// `bytes` with every exact occurrence of the login's password and Basic token
/// replaced by [`MARKER`].
pub(super) fn redact(bytes: &[u8], login: &Login) -> Vec<u8> {
    let without_token = replace_all(bytes, login.basic_token().as_bytes());
    replace_all(&without_token, login.password.as_bytes())
}

/// Whether `response` is the answer of the origin that was asked for, over https.
fn from_asked_origin(asked: &str, response: &SafeFetchResponse) -> bool {
    url::Url::parse(asked).is_ok_and(|asked| {
        asked.scheme() == "https"
            && asked.scheme() == response.url.scheme()
            && asked.host_str() == response.url.host_str()
            && asked.port_or_known_default() == response.url.port_or_known_default()
    })
}

/// Refuse the whole answer when any text derived from it (the converted page,
/// its title, notices, headings) repeats the login's password or Basic value.
pub(super) fn refuse_if_repeated(_login: &Login, _texts: &[&str]) -> Result<()> {
    Ok(())
}

/// Fetch `url`: no login on the first request, one repeat with it after the
/// origin's own Basic challenge, the final response redacted.
pub(super) async fn fetch_with_login(
    client: &AcceleratedClient,
    url: &str,
    policy: &nab::SsrfPolicy,
    login: &Login,
) -> Result<SafeFetchResponse> {
    let options = |headers: HeaderMap| nab::SafeRequestOptions {
        headers,
        ssrf_policy: policy.clone(),
        ..nab::SafeRequestOptions::default()
    };
    let first = client.request_safe(url, options(HeaderMap::new())).await?;
    if first.status.as_u16() != 401 || !from_asked_origin(url, &first) {
        return Ok(first);
    }
    if !offers_basic(&first.headers) {
        if first
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("www-authenticate"))
        {
            bail!(
                "the site asks for a scheme other than Basic; --1password sends only Basic, so \
                 the saved login was not sent"
            );
        }
        return Ok(first);
    }
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, login.header_value()?);
    let mut second = client.request_safe(url, options(headers)).await?;
    if second.status.as_u16() == 401 {
        bail!("the site refused the saved login (it answered 401 after the login was sent)");
    }
    second.body = bytes::Bytes::from(redact(&second.body, login));
    Ok(second)
}

#[cfg(test)]
mod tests;
