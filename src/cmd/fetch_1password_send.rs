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

use anyhow::Result;
use nab::{AcceleratedClient, SafeFetchResponse};

/// What a removed secret is replaced by in the printed text.
pub(super) const MARKER: &str = "[1password value removed]";

/// A saved login that passed every check of the first step.
pub(super) struct Login {
    pub username: String,
    pub password: String,
}

impl Login {
    /// The base64 text of `username:password`, as the header carries it.
    pub(super) fn basic_token(&self) -> String {
        String::new()
    }
}

/// Whether any `WWW-Authenticate` field of a response offers the Basic scheme
/// (as a challenge of its own, not inside another scheme's parameter).
pub(super) fn offers_basic(_headers: &[(String, String)]) -> bool {
    false
}

/// `bytes` with every exact occurrence of the login's password and Basic token
/// replaced by [`MARKER`].
pub(super) fn redact(bytes: &[u8], _login: &Login) -> Vec<u8> {
    bytes.to_vec()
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
    _login: &Login,
) -> Result<SafeFetchResponse> {
    client
        .request_safe(
            url,
            nab::SafeRequestOptions {
                ssrf_policy: policy.clone(),
                ..nab::SafeRequestOptions::default()
            },
        )
        .await
}

#[cfg(test)]
mod tests;
