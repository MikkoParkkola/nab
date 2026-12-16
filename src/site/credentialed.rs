// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! A GET that carries a credential: redirects are followed by hand.
//!
//! The caller's request builder must use a client that follows no redirect.
//! A redirect is followed (at most [`MAX_HOPS`] times) only when the caller
//! says the target may receive the credential; any other target is an error,
//! so the credential is never sent to a URL the caller did not approve.

use anyhow::{Context, Result, bail};
use reqwest::header::LOCATION;
use reqwest::{RequestBuilder, Response};
use url::Url;

/// Redirects followed after the first request.
const MAX_HOPS: usize = 3;

/// GET `start`, building each request (the first and every followed hop)
/// with `make`, which adds the credential. A redirect to a URL for which
/// `may_follow` is false is an error. Errors name URLs, never the credential.
pub(super) async fn get_following(
    start: &str,
    make: impl Fn(&str) -> RequestBuilder,
    may_follow: impl Fn(&Url) -> bool,
) -> Result<Response> {
    let mut current = Url::parse(start).with_context(|| format!("invalid URL '{start}'"))?;
    for _ in 0..=MAX_HOPS {
        let response = make(current.as_str())
            .send()
            .await
            .with_context(|| format!("request failed for '{current}'"))?;
        if !response.status().is_redirection() {
            return Ok(response);
        }
        let Some(next) = response
            .headers()
            .get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|location| current.join(location).ok())
        else {
            bail!("'{current}' answered a redirect without a usable Location");
        };
        if !may_follow(&next) {
            bail!("'{current}' redirected to '{next}', which does not receive the credential");
        }
        current = next;
    }
    bail!("too many redirects from '{start}'")
}
