// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The Google export read through the checked request path (MIK-11415
//! PROXY.2 and PROXY.3, group B).
//!
//! Every export of a document, sheet or slide deck is one GET with the
//! caller's browser Cookie header. It goes through
//! `AcceleratedClient::request_safe_tuned`: where nab resolves names, each
//! lookup runs off the runtime thread under a deadline and each hop is judged
//! on that answer (behind a proxy that resolves names itself, nothing is
//! looked up here), and a hop to a sign-in page ends the chain before
//! anything is sent to it.

use std::sync::LazyLock;

use anyhow::{Context, Result};
use bytes::Bytes;
use regex::Regex;
use url::Url;

use crate::http_client::{
    AcceleratedClient, BodyTooLarge, HopGate, HopTuning, ReadBody, SafeFetchConfig,
    SafeRequestOptions,
};
use crate::ssrf::SsrfPolicy;

/// The total time one hop of an export may take, from connecting to the end of
/// its body. Google converts a large document or sheet before it sends the
/// first byte, so the client's own 30 s is too short; 300 s also lets 100 MiB
/// arrive at about 2.8 Mbit/s. It is a fresh budget for each hop, not for the
/// whole chain, and not a setting.
pub(super) const EXPORT_HOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// The hop every authenticated export takes: from the document host to the
/// host that serves the converted file. The cookie is not sent there, which is
/// expected, so it needs no notice. Any other cross-origin hop still gets one.
/// Both arguments are origins (`scheme://host[:port]`).
fn google_download_hop(from: &str, to: &str) -> bool {
    let host_of = |origin: &str| -> Option<String> {
        let url = Url::parse(origin).ok()?;
        if url.scheme() != "https" {
            return None;
        }
        url.host_str().map(str::to_owned)
    };
    let (Some(from), Some(to)) = (host_of(from), host_of(to)) else {
        return false;
    };
    let from_document_host = from == "docs.google.com" || from == "drive.google.com";
    let to_download_host = ["googleusercontent.com", "usercontent.google.com"]
        .into_iter()
        .any(|domain| {
            to.strip_suffix(domain)
                .is_some_and(|rest| rest.ends_with('.'))
        });
    from_document_host && to_download_host
}

/// The user agent of every export request and hop: Google serves another
/// export to a client that does not look like a browser.
pub(super) const EXPORT_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
     AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// A redirect to a sign-in page: the cookie was not accepted.
#[derive(Debug)]
struct SignInRedirect(String);

impl std::fmt::Display for SignInRedirect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Google export redirected to login at {}. \
             Check that cookies are valid and not expired.",
            self.0
        )
    }
}

impl std::error::Error for SignInRedirect {}

/// Ends the chain at a hop to a sign-in page, before a request goes there.
/// The first URL is the caller's own and is never judged.
struct SignInGate {
    first: Url,
}

impl HopGate for SignInGate {
    fn admit<'a>(&'a self, url: &'a Url) -> futures::future::BoxFuture<'a, Result<()>> {
        let sign_in = *url != self.first && is_sign_in_page(url);
        Box::pin(std::future::ready(if sign_in {
            // The page's address without its query, its fragment or any user
            // information: a sign-in redirect carries the way back and tokens
            // there, and the message may be captured.
            Err(SignInRedirect(without_query(url)).into())
        } else {
            Ok(())
        }))
    }
}

/// Whether `url` is a Google sign-in page: its host is the accounts host or its
/// first path segment is `signin`. The address is read as an address: text
/// that only mentions a sign-in page (in a query, in another host name, in the
/// middle of a path) is not one.
fn is_sign_in_page(url: &Url) -> bool {
    let accounts_host = url.host_str().is_some_and(|host| {
        host.trim_end_matches('.')
            .eq_ignore_ascii_case("accounts.google.com")
    });
    let signin_path = url
        .path_segments()
        .and_then(|mut segments| segments.next())
        .is_some_and(|first| first.eq_ignore_ascii_case("signin"));
    accounts_host || signin_path
}

/// `url` reduced to its scheme, host and path: a query may hold a signed token
/// and an address may carry user information.
fn without_query(url: &Url) -> String {
    let mut url = url.clone();
    url.set_query(None);
    url.set_fragment(None);
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.to_string()
}

/// `text` with every web address in it reduced to its scheme, host and path.
/// A backstop for text of unknown origin. An address ends only at white space
/// or an angle bracket or a double quote (the url crate percent-encodes those
/// in a query, so an address it printed never holds one), so a character that
/// may legally sit in a query (a parenthesis, a bracket) never ends the scan
/// inside a token. An address that cannot be parsed cannot be cut either (it
/// may hold a login or a secret path), so it is replaced whole. The text of a
/// transport failure is not left to this scan: see [`transport_text`].
fn without_secrets(text: &str) -> String {
    static ADDRESS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)https?://[^\s"<>]+"#).expect("an address pattern"));
    ADDRESS
        .replace_all(text, |found: &regex::Captures| {
            Url::parse(&found[0]).map_or_else(
                |_| "<address removed>".to_owned(),
                |url| without_query(&url),
            )
        })
        .into_owned()
}

/// The message of a transport failure with its own request address replaced,
/// by exact match, with that address cut to scheme, host and path. The address
/// is the failure's own field, so no character of a query can end the match.
fn transport_text(error: &reqwest::Error) -> String {
    let shown = error.to_string();
    match error.url() {
        Some(url) => shown.replace(url.as_str(), &without_query(url)),
        None => shown,
    }
}

/// A copy of `cause` when callers decide on its type: an SSRF refusal (its text
/// cut like any other), a client that cannot take the checked path, a redirect
/// limit, an answer over its cap. Each is a leaf, so it can stand as the root
/// of a rebuilt chain.
fn typed_leaf(cause: &(dyn std::error::Error + 'static)) -> Option<anyhow::Error> {
    if let Some(crate::error::NabError::SsrfBlocked(text)) = cause.downcast_ref() {
        return Some(crate::error::NabError::SsrfBlocked(without_secrets(text)).into());
    }
    if cause.is::<crate::http_client::RouteUnknown>() {
        return Some(crate::http_client::RouteUnknown.into());
    }
    if let Some(big) = cause.downcast_ref::<BodyTooLarge>() {
        return Some(BodyTooLarge { cap: big.cap }.into());
    }
    cause
        .downcast_ref::<crate::http_client::TooManyRedirects>()
        .map(|redirects| {
            crate::http_client::TooManyRedirects {
                limit: redirects.limit,
            }
            .into()
        })
}

/// `error` with every web address in its chain cut to scheme, host and path:
/// the download address carries a signed token in its query, and the message
/// may be captured. Every error takes the same path, whatever its type or
/// whether a transport failure is in it (a refusal of a redirect target can
/// quote the address too). The chain is rebuilt from its messages: a transport
/// failure's own address is replaced by exact match, any other text by the
/// scan of [`without_secrets`]; a typed leaf that callers decide on (see
/// [`typed_leaf`]) stays the root of the rebuilt chain.
fn without_url(error: &anyhow::Error) -> anyhow::Error {
    let mut layers = Vec::new();
    let mut root = None;
    for cause in error.chain() {
        if let Some(leaf) = typed_leaf(cause) {
            root = Some(leaf);
            break;
        }
        let text = match cause.downcast_ref::<reqwest::Error>() {
            Some(transport) => transport_text(transport),
            None => cause.to_string(),
        };
        layers.push(without_secrets(&text));
    }
    let root = root.unwrap_or_else(|| anyhow::anyhow!(layers.pop().unwrap_or_default()));
    layers.into_iter().rev().fold(root, anyhow::Error::context)
}

/// The export at `url` as bytes, read through `client` under the SSRF
/// `policy`. The caller's cookie goes to the first origin only (the checked
/// loop drops it on a hop to another origin); an answer past `cap` bytes is
/// refused, never returned cut. Every error leaves here cleaned of addresses
/// (see [`without_url`]): the one exit, so no early return can skip it.
pub(super) async fn export_bytes(
    client: &AcceleratedClient,
    url: &str,
    cookie_header: &str,
    policy: SsrfPolicy,
    cap: usize,
) -> Result<Bytes> {
    read_export_uncleaned(client, url, cookie_header, policy, cap)
        .await
        .map_err(|error| without_url(&error))
}

/// [`export_bytes`] before its errors are cleaned.
async fn read_export_uncleaned(
    client: &AcceleratedClient,
    url: &str,
    cookie_header: &str,
    policy: SsrfPolicy,
    cap: usize,
) -> Result<Bytes> {
    let first: Url = url.parse().context("invalid export URL")?;
    let shown = without_query(&first);
    let mut options = SafeRequestOptions {
        config: SafeFetchConfig {
            max_body_size: cap,
            prefer_markdown: false,
            ..SafeFetchConfig::default()
        },
        ssrf_policy: policy,
        ..SafeRequestOptions::default()
    };
    options.headers.insert(
        reqwest::header::COOKIE,
        reqwest::header::HeaderValue::from_str(cookie_header)
            .context("the cookie is not a valid header value")?,
    );
    let gate = SignInGate { first };
    let tuning = HopTuning {
        total_timeout: Some(EXPORT_HOP_TIMEOUT),
        expected_hop: Some(google_download_hop),
    };
    // Any status but a success decides the result: its body is not read, so a
    // stalled body behind a 3xx, 4xx or 5xx never hides the status.
    let response = client
        .request_safe_tuned(
            url,
            options,
            &gate,
            ReadBody::UnlessStatus(|status| !status.is_success()),
            tuning,
        )
        .await
        .context("Failed to fetch Google export URL")?;
    if !response.status.is_success() {
        anyhow::bail!(
            "Google export returned HTTP {} for {shown}",
            response.status
        );
    }
    if response.truncated {
        return Err(anyhow::Error::new(BodyTooLarge { cap }))
            .context("Failed to read Google export response body");
    }
    if let Some(note) = response.cap_note() {
        anyhow::bail!("Google export answer is incomplete: {note}");
    }
    Ok(response.body)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod signin_tests;
