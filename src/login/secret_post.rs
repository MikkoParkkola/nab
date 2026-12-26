// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The checked transport of a login: the login page GET and the credential
//! POST. Both go on the client's own redirect-free twin, and every hop is
//! followed and checked here, never by the HTTP client: on a guarded client (a
//! nab-built one, or a named session's) each hop is approved under the same
//! SSRF policy as an ordinary request on it, and pinned to the approved
//! address on the routes where nab resolves the name itself (not through a
//! proxy that resolves it, nor Tor, which checks scheme and IP literals only).
//! A password or OTP goes only to the login host, over HTTPS once
//! any hop of the flow used HTTPS; a 307/308 sends it again only to the same
//! origin (or from port 80 (http) to port 443 (https) on the same host), and
//! a 301/302/303 turns the request into a GET without it.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::net::SocketAddr;

use anyhow::{Context, Result};
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, COOKIE, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Method, Response, StatusCode};
use url::Url;

use super::{
    MAX_SECRET_REDIRECTS, SecretTarget, SecretTransport, ensure_authorized, redirect_refusal,
};
use crate::http_client::{
    AcceleratedClient, PreLookup, SecretPost, connect_context, same_origin,
    should_redirect_with_get, strip_cross_origin_redirect_headers,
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
/// credentials; and when a hop (the first one and every continuation of a
/// redirect) leaves the login origin (another host, another port, another
/// scheme other than the one-way `http:80` to `https:443` upgrade), drops to plain
/// HTTP once the flow used HTTPS, sends the body to another origin, is denied
/// by the SSRF policy, or when there are too many hops.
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

    // The first hop (the form's own action) is refused with the bare rule;
    // every continuation is judged when the response that names it is handled
    // (below), so the one the hop limit would hide is still named.
    ensure_authorized(target.login_url, url.as_str(), target.transport)?;
    for _ in 0..MAX_SECRET_REDIRECTS {
        // Kept in the target, so a later step (the OTP) knows HTTPS was reached.
        target.transport = target.transport.after(url.as_str());
        if let Some(from) = &previous {
            strip_cross_origin_redirect_headers(&mut extra, from, &url);
        }

        let (twin, resolved) = hops.for_url(&url).await?;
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
        ensure_authorized(target.login_url, next.as_str(), target.transport)
            .map_err(|refusal| redirect_refusal("the login's redirect", &refusal))?;
        if body.is_some() && switches_to_get(response.status()) {
            body = None;
        }
        previous = Some(std::mem::replace(&mut url, next));
    }
    anyhow::bail!("Too many redirects while submitting credentials")
}

/// Which redirects a checked GET follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RedirectScope {
    /// The login page fetch: a redirect is followed only while it stays on the
    /// origin the login started on (or goes from plain HTTP port 80 to HTTPS
    /// port 443 of the same host); any other redirect is refused before it is
    /// sent, with an error that names it (`page_hop_step`).
    OwnOrigin,
    /// Only redirects that stay on the origin of the first URL. A redirect to
    /// another origin is NOT sent: the cookie rules look at hosts and paths,
    /// never ports or schemes beyond `Secure`, so following it could hand a
    /// session to another service.
    SameOriginOnly,
}

/// What a checked GET ended on.
pub(super) struct Fetched {
    /// The last response (the redirect itself when the chain was stopped).
    pub(super) response: Response,
    /// The transport after every hop, so an HTTPS hop anywhere on the way
    /// keeps the secrets on HTTPS.
    pub(super) transport: SecretTransport,
    /// The origin the chain would have gone to when it stopped because the
    /// next hop left the origin ([`RedirectScope::SameOriginOnly`] only).
    pub(super) left_origin: Option<Url>,
}

/// A [`RedirectScope::SameOriginOnly`] fetch found no cookie to send to a hop
/// (none was supplied, or the site removed or expired it): nothing is sent to
/// that hop, because an answer that did not carry the session proves nothing.
#[derive(Debug)]
pub(super) struct NoSessionCookie;

impl std::fmt::Display for NoSessionCookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no session cookie is left to send")
    }
}

impl std::error::Error for NoSessionCookie {}

/// GET `url` on the same redirect-free clients as [`post_secret`], following
/// redirects here as `scope` says: for a named session every hop, the first
/// included, is approved under the SSRF policy and pinned to the approved
/// address, and the session's cookie store is used throughout. The one
/// traversal of the login page fetch and the session replay.
///
/// A session replay ([`RedirectScope::SameOriginOnly`]) reads its `Cookie`
/// header from the store once per hop, after the hop is approved, and sends
/// exactly that value: the store is not read again when the request goes out,
/// so a cookie that expires in between cannot leave a cookieless request that
/// still counts. A hop with no cookie is not sent ([`NoSessionCookie`]).
///
/// # Errors
///
/// Fails, before anything is sent, for a client that cannot submit
/// credentials; and when a hop is denied by the SSRF policy, a request fails
/// or there are too many hops.
pub(super) async fn fetch_checked(
    client: &AcceleratedClient,
    url: &str,
    scope: RedirectScope,
) -> Result<Fetched> {
    let mut hops = HopClients::new(client.secret_post_client()?);
    let start = Url::parse(url).context("Invalid login URL")?;
    let mut url = start.clone();
    let mut transport = SecretTransport::AnyScheme;
    for _ in 0..MAX_SECRET_REDIRECTS {
        transport = transport.after(url.as_str());
        let (hop, resolved) = hops.for_url(&url).await?;
        let mut request = hop.get(url.as_str());
        if scope == RedirectScope::SameOriginOnly {
            // Picked once, after the approval; an explicit header is used
            // as it is (the HTTP client adds the store's cookies only when
            // none is set).
            let cookie = client
                .cookie_header_for(&url)
                .ok_or_else(|| anyhow::Error::new(NoSessionCookie))?;
            request = request.header(COOKIE, cookie);
        }
        let response = request.send().await.map_err(|error| {
            connect_context(error, resolved, url.host_str().unwrap_or_default())
        })?;
        let fetched = |response, left_origin| Fetched {
            response,
            transport,
            left_origin,
        };
        let Some(next) = next_hop(&url, &response) else {
            return Ok(fetched(response, None));
        };
        if scope == RedirectScope::SameOriginOnly && !same_origin(&start, &next) {
            return Ok(fetched(response, Some(next)));
        }
        if scope == RedirectScope::OwnOrigin {
            // Judged when the response that names it is handled, so the hop
            // that would be the eleventh is still named, not hidden by the limit.
            transport = page_hop_step(&start, &next, transport)?;
        }
        url = next;
    }
    anyhow::bail!("Too many redirects while fetching the page")
}

/// The step of the login page walk from the page just answered to `next`: the
/// hop must be authorized against the login URL `start` with the sticky
/// transport (the one rule, `ensure_authorized`), else the walk stops here with
/// an error that names it and says what to do. Returns the transport after it.
pub(super) fn page_hop_step(
    start: &Url,
    next: &Url,
    transport: SecretTransport,
) -> Result<SecretTransport> {
    ensure_authorized(start.as_str(), next.as_str(), transport)
        .map_err(|refusal| redirect_refusal("the login page's redirect", &refusal))?;
    Ok(transport.after(next.as_str()))
}

/// The redirect-free clients one checked request chain sends through: one
/// pinned to each approved host and address, and one unpinned. The chain
/// owns the lookup that vets its names: each hop's name is looked up off the
/// runtime thread, under a deadline, and approved on that very answer.
struct HopClients<'a> {
    post: &'a SecretPost,
    lookup: PreLookup,
    pinned: HashMap<(String, SocketAddr), Client>,
    /// Clients no pin applies to, one per origin: the proxy that carries a
    /// request (or none) depends on the URL, not only on the host.
    plain: HashMap<String, Client>,
}

impl<'a> HopClients<'a> {
    fn new(post: &'a SecretPost) -> Self {
        Self {
            post,
            lookup: PreLookup::default(),
            pinned: HashMap::new(),
            plain: HashMap::new(),
        }
    }

    /// The client for a request to `url`, once the SSRF policy (if any)
    /// approved it; pinned to the approved address wherever nab resolves the
    /// name (no proxy, or a socks4/socks5 proxy), not where a proxy resolves
    /// it. Keyed by origin and address, so a client pinned for one host is
    /// never used for another host on the same address. Also returns that
    /// address when the request is pinned to it (`None` for a request whose
    /// proxy resolves the name), so a connection failure can say where nab
    /// went. A client with no guard looks nothing up.
    async fn for_url(&mut self, url: &Url) -> Result<(Client, Option<SocketAddr>)> {
        let approved = self.post.admit_hop(url, &self.lookup).await?;
        let client = match approved {
            Some(addr) => {
                url.host_str().context("No host in URL")?;
                let origin = url.origin().ascii_serialization();
                match self.pinned.entry((origin, addr)) {
                    Entry::Occupied(slot) => slot.get().clone(),
                    Entry::Vacant(slot) => {
                        let client = self.post.client(url, Some(addr))?;
                        slot.insert(client).clone()
                    }
                }
            }
            None => match self.plain.entry(url.origin().ascii_serialization()) {
                Entry::Occupied(slot) => slot.get().clone(),
                Entry::Vacant(slot) => slot.insert(self.post.client(url, None)?).clone(),
            },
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
/// stronger channel. `ensure_authorized` applies it between the login URL and
/// every hop of a credential POST; since each hop is authorized against the
/// login URL, the one pair of authorized hops this would refuse (the HTTPS
/// upgrade back to plain HTTP) is already refused there by the sticky HTTPS
/// state, so the loop has no separate body check.
pub(super) fn body_may_follow(from: &Url, next: &Url) -> bool {
    same_origin(from, next)
        || (from.scheme() == "http"
            && next.scheme() == "https"
            && from.host_str().map(str::to_ascii_lowercase)
                == next.host_str().map(str::to_ascii_lowercase)
            && from.port_or_known_default() == Some(80)
            && next.port_or_known_default() == Some(443))
}
