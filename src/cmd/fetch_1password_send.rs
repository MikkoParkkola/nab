// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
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
use zeroize::{Zeroize, Zeroizing};

/// What a removed secret is replaced by in the printed text.
pub(super) const MARKER: &str = "[1password value removed]";

/// A saved login that passed every check of the first step.
pub(super) struct Login {
    pub username: String,
    pub password: String,
}

/// Wipes both fields when a login goes out of use.
impl Drop for Login {
    fn drop(&mut self) {
        self.username.zeroize();
        self.password.zeroize();
    }
}

/// Prints no field: a login must not reach a log or an error by accident.
impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Login(redacted)")
    }
}

impl Login {
    /// The base64 text of `username:password`, as the header carries it, wiped
    /// when dropped.
    pub(super) fn basic_token(&self) -> Zeroizing<String> {
        let pair = Zeroizing::new(format!("{}:{}", self.username, self.password));
        Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(pair.as_bytes()))
    }

    /// The `Authorization` header value, marked sensitive so no formatter prints it.
    fn header_value(&self) -> Result<HeaderValue> {
        let token = self.basic_token();
        let text = Zeroizing::new(format!("Basic {}", token.as_str()));
        let mut value = HeaderValue::from_str(&text)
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
            // A part opens a challenge when its first word is a scheme: no `=`
            // in the word and none right after it (a parameter may be written
            // `name = value`); otherwise it belongs to the challenge before it.
            let part = part.trim_start();
            let word = part.split_whitespace().next().unwrap_or_default();
            let is_parameter =
                word.contains('=') || part[word.len()..].trim_start().starts_with('=');
            !is_parameter && word.eq_ignore_ascii_case("basic")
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
    let token = login.basic_token();
    let without_token = replace_all(bytes, token.as_bytes());
    replace_all(&without_token, login.password.as_bytes())
}

/// Whether `response` is the answer of the origin that was asked for, over https.
fn from_asked_origin(asked: &str, response: &SafeFetchResponse) -> bool {
    url::Url::parse(asked).is_ok_and(|parsed| parsed.scheme() == "https")
        && super::same_origin_as_asked(response.url.as_str(), asked)
}

/// Whether a response of this media type (parameters ignored) is text nab
/// prints, as opposed to a file it saves.
fn is_text(content_type: &str) -> bool {
    let kind = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    kind.starts_with("text/")
        || kind == "application/json"
        || kind.ends_with("+json")
        || kind.ends_with("/xml")
        || kind.ends_with("+xml")
        || kind.contains("javascript")
}

/// Whether the declared charset (none declared counts) lets a byte-level
/// replacement of the login's text work: UTF-8 and ASCII always; the
/// single-byte charsets that keep ASCII as itself only when the login is ASCII
/// too (a UTF-8 spelling of a non-ASCII login is other characters there).
fn byte_replaceable(content_type: &str, ascii_login: bool) -> bool {
    let lower = content_type.to_ascii_lowercase();
    match lower.split("charset=").nth(1) {
        None => true,
        Some(rest) => {
            let name = rest
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .trim_matches('"');
            matches!(name, "utf-8" | "utf8" | "us-ascii" | "ascii")
                || (ascii_login
                    && matches!(
                        name,
                        "iso-8859-1" | "latin1" | "iso-8859-15" | "windows-1252" | "cp1252"
                    ))
        }
    }
}

fn holds(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// The refusal of an answer that repeats the login where nab cannot screen it.
fn unscreenable() -> anyhow::Error {
    anyhow::anyhow!(
        "the site's answer repeats the saved login in a form nab cannot screen, so it was not \
         delivered"
    )
}

/// The answer after the login was sent. A UTF-8 or ASCII text body has the
/// login's exact strings replaced by the marker; anything that repeats the
/// login and cannot be replaced safely (a file, text in another encoding, text
/// whose decoding shows the login again) is refused instead of being altered
/// or printed.
fn screened(mut response: SafeFetchResponse, login: &Login) -> Result<SafeFetchResponse> {
    let token = login.basic_token();
    let shows = |text: &str| text.contains(&login.password) || text.contains(token.as_str());
    // Header names and values too, so a header that is printed one day cannot
    // carry an echo past this check.
    if response
        .headers
        .iter()
        .any(|(name, value)| shows(name) || shows(value))
    {
        return Err(unscreenable());
    }
    let repeats =
        |body: &[u8]| holds(body, login.password.as_bytes()) || holds(body, token.as_bytes());
    if repeats(&response.body) {
        // The marker must not itself hold a secret, or it could not be told apart.
        let replaceable = is_text(&response.content_type)
            && byte_replaceable(
                &response.content_type,
                login.username.is_ascii() && login.password.is_ascii(),
            )
            && !MARKER.contains(&login.password)
            && !MARKER.contains(token.as_str());
        if !replaceable {
            return Err(unscreenable());
        }
        response.body = bytes::Bytes::from(redact(&response.body, login));
    }
    let decoded = nab::content::charset::decode_body(&response.body, &response.content_type);
    if shows(&decoded) {
        return Err(unscreenable());
    }
    Ok(response)
}

/// Refuse the whole answer when any text derived from it (the converted page,
/// its title, notices, headings) repeats the login's password or Basic value:
/// the page converter decodes character references, so text that did not show
/// the login in the raw bytes can show it here.
pub(super) fn refuse_if_repeated(login: &Login, texts: &[&str]) -> Result<()> {
    let token = login.basic_token();
    if texts
        .iter()
        .any(|text| text.contains(&login.password) || text.contains(token.as_str()))
    {
        return Err(unscreenable());
    }
    Ok(())
}

/// Whether the saved login went out on a fetch, and when it did not, why (the
/// reason is for one plain line on stderr).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Delivery {
    Sent,
    NotSent,
    NotSentBecause(&'static str),
}

/// [`fetch_with_login_sent`] without the flag, for the tests.
#[cfg(test)]
pub(super) async fn fetch_with_login(
    client: &AcceleratedClient,
    url: &str,
    policy: &nab::SsrfPolicy,
    login: &Login,
) -> Result<SafeFetchResponse> {
    fetch_with_login_sent(client, url, policy, login)
        .await
        .map(|(response, _)| response)
}

/// Fetch `url`: no login on the first request, one repeat with it after the
/// origin's own Basic challenge, the final response screened. The flag says
/// whether the login was sent; a response without it needs no screening.
pub(super) async fn fetch_with_login_sent(
    client: &AcceleratedClient,
    url: &str,
    policy: &nab::SsrfPolicy,
    login: &Login,
) -> Result<(SafeFetchResponse, Delivery)> {
    let options = |headers: HeaderMap| nab::SafeRequestOptions {
        headers,
        ssrf_policy: policy.clone(),
        ..nab::SafeRequestOptions::default()
    };
    let first = client.request_safe(url, options(HeaderMap::new())).await?;
    if first.status.as_u16() != 401 {
        return Ok((first, Delivery::NotSent));
    }
    if !from_asked_origin(url, &first) {
        return Ok((
            first,
            Delivery::NotSentBecause("the 401 came from another origin than the one asked for"),
        ));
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
        return Ok((
            first,
            Delivery::NotSentBecause("the site answered 401 without asking for Basic"),
        ));
    }
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, login.header_value()?);
    let second = client.request_safe(url, options(headers)).await?;
    if second.status.as_u16() == 401 {
        bail!("the site refused the saved login (it answered 401 after the login was sent)");
    }
    Ok((screened(second, login)?, Delivery::Sent))
}

#[cfg(test)]
mod tests;
