//! The checked transport of a login: the login page GET and the credential
//! POST. Both go on the client's own redirect-free twin, and every hop is
//! followed and checked here, never by the HTTP client: for a named session
//! each hop is approved under the SSRF policy and pinned to the approved
//! address. A password or OTP goes only to the login host, over HTTPS once
//! any hop of the flow used HTTPS; a 307/308 sends it again only to the same
//! origin (or from port 80 (http) to port 443 (https) on the same host), and
//! a 301/302/303 turns the request into a GET without it.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::net::SocketAddr;

use anyhow::{Context, Result};
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Method, Response, StatusCode};
use url::Url;

use super::{MAX_SECRET_REDIRECTS, SecretTarget, SecretTransport, ensure_same_host};
use crate::http_client::{
    AcceleratedClient, SecretPost, connect_context, same_origin, should_redirect_with_get,
    strip_cross_origin_redirect_headers,
};

/// POST `body` to `target`, following redirects itself. A 301/302/303 turns
/// the request into a GET without the body for this hop and every later one;
/// a 307/308 sends the body again, but only to the same origin (or from port
/// 80 (http) to port 443 (https) on the same host). A redirect without a
/// usable `Location` is returned to the caller, not followed.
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
    let mut hops = HopClients::new(client.secret_post_client()?);
    let mut url = Url::parse(&target.action_url).context("Invalid form action")?;
    let mut previous: Option<Url> = None;
    let mut body = Some(body);
    let mut extra = header_map(headers)?;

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

        let (twin, resolved) = hops.for_url(&url)?;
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

        let response = request.send().await.map_err(|error| {
            connect_context(error, resolved, url.host_str().unwrap_or_default())
        })?;
        let Some(next) = next_hop(&url, &response) else {
            return Ok(response);
        };
        if body.is_some() && switches_to_get(response.status()) {
            body = None;
        }
        previous = Some(std::mem::replace(&mut url, next));
    }
    anyhow::bail!("Too many redirects while submitting credentials")
}

/// GET `url` to replay a session, on the same redirect-free clients as
/// [`fetch_login_page`], following only redirects that stay on the origin of
/// `url`. A redirect to another origin is NOT sent: the cookie rules look at
/// hosts and paths, never ports or schemes beyond `Secure`, so following it
/// could hand the session to another service. Returns the last response and
/// whether the chain stopped because the next hop left the origin (then the
/// response is the redirect itself).
///
/// # Errors
///
/// Fails, before anything is sent, for a client that cannot submit
/// credentials; and when a hop is denied by the SSRF policy, a request fails
/// or there are too many hops.
pub(super) async fn fetch_replay_page(
    client: &AcceleratedClient,
    url: &str,
) -> Result<(Response, bool)> {
    let mut hops = HopClients::new(client.secret_post_client()?);
    let start = Url::parse(url).context("Invalid login URL")?;
    let mut url = start.clone();
    for _ in 0..MAX_SECRET_REDIRECTS {
        let (hop, resolved) = hops.for_url(&url)?;
        let response = hop.get(url.as_str()).send().await.map_err(|error| {
            connect_context(error, resolved, url.host_str().unwrap_or_default())
        })?;
        let Some(next) = next_hop(&url, &response) else {
            return Ok((response, false));
        };
        if !same_origin(&start, &next) {
            return Ok((response, true));
        }
        url = next;
    }
    anyhow::bail!("Too many redirects while replaying the session")
}

/// GET the login page at `url`, following redirects here, on the same
/// redirect-free clients as [`post_secret`]: for a named session every hop,
/// the first included, is approved under the SSRF policy and pinned to the
/// approved address, and the session's cookie store is used throughout.
/// Returns the final response and the transport after every hop, so an HTTPS
/// hop anywhere on the way keeps the secrets on HTTPS.
///
/// # Errors
///
/// Fails, before anything is sent, for a client that cannot submit
/// credentials; and when a hop is denied by the SSRF policy, a request fails
/// or there are too many hops.
pub(super) async fn fetch_login_page(
    client: &AcceleratedClient,
    url: &str,
) -> Result<(Response, SecretTransport)> {
    let mut hops = HopClients::new(client.secret_post_client()?);
    let mut url = Url::parse(url).context("Invalid login URL")?;
    let mut transport = SecretTransport::AnyScheme;
    for _ in 0..MAX_SECRET_REDIRECTS {
        transport = transport.after(url.as_str());
        let (client, resolved) = hops.for_url(&url)?;
        let response = client.get(url.as_str()).send().await.map_err(|error| {
            connect_context(error, resolved, url.host_str().unwrap_or_default())
        })?;
        let Some(next) = next_hop(&url, &response) else {
            return Ok((response, transport));
        };
        url = next;
    }
    anyhow::bail!("Too many redirects while fetching the login page")
}

/// The redirect-free clients one checked request chain sends through: one
/// pinned to each approved host and address, and one unpinned.
struct HopClients<'a> {
    post: &'a SecretPost,
    pinned: HashMap<(String, SocketAddr), Client>,
    plain: Option<Client>,
}

impl<'a> HopClients<'a> {
    fn new(post: &'a SecretPost) -> Self {
        Self {
            post,
            pinned: HashMap::new(),
            plain: None,
        }
    }

    /// The client for a request to `url`, once the SSRF policy (if any)
    /// approved it; pinned to the approved address unless a proxy carries the
    /// request. Keyed by host and address, so a client pinned for one host is
    /// never used for another host on the same address. Also returns that
    /// address when the request is pinned to it (`None` for a request a proxy
    /// carries), so a connection failure can say where nab went.
    fn for_url(&mut self, url: &Url) -> Result<(Client, Option<SocketAddr>)> {
        let approved = self.post.approve(url)?;
        let client = match approved {
            Some(addr) => {
                let host = url.host_str().context("No host in URL")?.to_owned();
                match self.pinned.entry((host, addr)) {
                    Entry::Occupied(slot) => slot.get().clone(),
                    Entry::Vacant(slot) => {
                        let client = self.post.client(Some((&slot.key().0, addr)))?;
                        slot.insert(client).clone()
                    }
                }
            }
            None => {
                if let Some(client) = &self.plain {
                    client.clone()
                } else {
                    self.plain.insert(self.post.client(None)?).clone()
                }
            }
        };
        Ok((client, approved))
    }
}

/// Where a redirect reply to `url` points, if it is a redirect with a usable
/// `Location`.
fn next_hop(url: &Url, response: &Response) -> Option<Url> {
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok());
    crate::ssrf::redirect_location(url.as_str(), response.status().as_u16(), location)
        .and_then(|next| Url::parse(&next).ok())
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
/// on port 80 to HTTPS on port 443, which only moves the secret to a
/// stronger channel.
pub(super) fn body_may_follow(from: &Url, next: &Url) -> bool {
    same_origin(from, next)
        || (from.scheme() == "http"
            && next.scheme() == "https"
            && from.host_str().map(str::to_ascii_lowercase)
                == next.host_str().map(str::to_ascii_lowercase)
            && from.port_or_known_default() == Some(80)
            && next.port_or_known_default() == Some(443))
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
