//! The credential POST. A password or OTP is sent on the client's own
//! redirect-free twin, and every hop is followed and checked here, never by
//! the HTTP client: the destination must be the login host, HTTPS once the
//! flow has used HTTPS, the same origin when the body is sent again, and, for
//! a named session, approved under the SSRF policy and pinned to the approved
//! address.

use std::collections::HashMap;
use std::net::SocketAddr;

use anyhow::{Context, Result};
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Method, Response, StatusCode};
use url::Url;

use super::{MAX_SECRET_REDIRECTS, SecretTarget, ensure_same_host};
use crate::http_client::{
    AcceleratedClient, same_origin, should_redirect_with_get, strip_cross_origin_redirect_headers,
};

/// POST `body` to `target`, following redirects itself. A 301/302/303 turns
/// the request into a GET without the body for this hop and every later one;
/// a 307/308 sends the body again, but only to the same origin (or the same
/// host upgraded from plain HTTP to HTTPS on the default ports). A redirect
/// without a usable `Location` is returned to the caller, not followed.
///
/// # Errors
///
/// Fails, before anything is sent, for a client that cannot submit
/// credentials; and when a hop leaves the login host, drops to plain HTTP,
/// sends the body to another origin, is denied by the SSRF policy, or when
/// there are too many hops.
pub(super) async fn post_secret(
    client: &AcceleratedClient,
    target: &mut SecretTarget<'_>,
    headers: &[(&str, &str)],
    body: &str,
) -> Result<Response> {
    let post = client.secret_post_client()?;
    let mut url = Url::parse(&target.action_url).context("Invalid form action")?;
    let mut previous: Option<Url> = None;
    let mut body = Some(body);
    let mut extra = header_map(headers)?;
    // One client per approved address within this call.
    let mut pinned_clients: HashMap<SocketAddr, Client> = HashMap::new();
    let mut plain_client: Option<Client> = None;

    for _ in 0..MAX_SECRET_REDIRECTS {
        ensure_same_host(target.login_url, url.as_str(), target.transport)?;
        if let (Some(_), Some(from)) = (body, &previous) {
            ensure_body_may_follow(from, &url)?;
        }
        // Kept in the target, so a later step (the OTP) knows HTTPS was reached.
        target.transport = target.transport.after(url.as_str());
        if let Some(from) = &previous {
            strip_cross_origin_redirect_headers(&mut extra, from, &url);
        }

        let pinned = post.approve(&url)?;
        let twin = match pinned {
            Some(addr) => {
                if let Some(client) = pinned_clients.get(&addr) {
                    client.clone()
                } else {
                    let host = url.host_str().context("No host in redirect target")?;
                    let client = post.client(Some((host, addr)))?;
                    pinned_clients.insert(addr, client.clone());
                    client
                }
            }
            None => {
                if let Some(client) = &plain_client {
                    client.clone()
                } else {
                    let client = post.client(None)?;
                    plain_client = Some(client.clone());
                    client
                }
            }
        };

        let mut request = match body {
            Some(body) => {
                let chunk = futures::future::ready(Ok::<_, std::io::Error>(body.to_owned()));
                let stream = reqwest::Body::wrap_stream(futures::stream::once(chunk));
                twin.post(url.as_str())
                    .header(CONTENT_TYPE, target.content_type)
                    .header(CONTENT_LENGTH, body.len())
                    .body(stream)
            }
            None => twin.get(url.as_str()),
        };
        request = request.headers(extra.clone());

        let response = request.send().await?;
        let status = response.status();
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok());
        let Some(next) = crate::ssrf::redirect_location(url.as_str(), status.as_u16(), location)
            .and_then(|next| Url::parse(&next).ok())
        else {
            return Ok(response);
        };
        if body.is_some() && switches_to_get(status) {
            body = None;
        }
        previous = Some(std::mem::replace(&mut url, next));
    }
    anyhow::bail!("Too many redirects while submitting credentials")
}

fn switches_to_get(status: StatusCode) -> bool {
    should_redirect_with_get(status, &Method::POST)
}

fn header_map(headers: &[(&str, &str)]) -> Result<HeaderMap> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.insert(
            HeaderName::from_bytes(name.as_bytes()).context("Invalid header name")?,
            HeaderValue::from_str(value).context("Invalid header value")?,
        );
    }
    Ok(map)
}

/// Whether a request that carries the password may be sent again to `next`
/// after `from`: the same origin, or the same host upgraded from plain HTTP
/// to HTTPS on the default ports, which only moves the secret to a stronger
/// channel.
pub(super) fn body_may_follow(from: &Url, next: &Url) -> bool {
    same_origin(from, next)
        || (from.scheme() == "http"
            && next.scheme() == "https"
            && from.host_str().map(str::to_ascii_lowercase)
                == next.host_str().map(str::to_ascii_lowercase)
            && from.port().is_none()
            && next.port().is_none())
}

fn ensure_body_may_follow(from: &Url, next: &Url) -> Result<()> {
    if body_may_follow(from, next) {
        return Ok(());
    }
    anyhow::bail!(
        "Refusing to submit credentials to another origin: {} to {}",
        from.origin().ascii_serialization(),
        next.origin().ascii_serialization()
    )
}
