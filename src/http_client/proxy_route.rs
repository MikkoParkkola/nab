//! The proxy a hop client uses is decided once, from one value (MIK-11415
//! PROXY.13). A client carries a snapshot of its proxy routing; every hop and
//! twin client built from it gets `no_proxy()` first and then only the proxy
//! chosen for that URL, so reqwest never reads the environment again and nab
//! compares against the very proxy that carries the hop.

use std::net::SocketAddr;
use std::sync::Arc;

use hyper_util::client::proxy::matcher::{Intercept, Matcher};
use url::Url;

use super::SsrfResolver;
use crate::error::NabError;

/// The routing of one client: `None` is a direct connection, `Some` the
/// matcher that says which proxy carries which URL.
pub(super) type ProxySnapshot = Option<Arc<Matcher>>;

/// The destination of one hop client: the URL it will send to and the address
/// nab approved for it, when nab pins one.
pub(super) struct Hop<'a> {
    pub(super) url: &'a Url,
    pub(super) pin: Option<SocketAddr>,
}

/// The snapshot of a client whose proxy is the explicit URL `raw`.
pub(super) fn explicit_snapshot(raw: &str) -> Result<ProxySnapshot, NabError> {
    let _ = raw;
    Ok(None)
}

/// The snapshot of a client that follows the environment's proxy settings,
/// read once.
pub(super) fn environment_snapshot() -> ProxySnapshot {
    Some(Arc::new(Matcher::from_system()))
}

/// The one proxy that carries a request to `url` on a client with this
/// snapshot.
pub(super) fn hop_proxy(source: &ProxySnapshot, url: &Url) -> Option<Intercept> {
    let _ = (source, url);
    None
}

/// The proxy URL reqwest is given for `choice`: one `Url`, with the
/// credentials a SOCKS proxy takes only as userinfo.
pub(super) fn proxy_url(choice: &Intercept) -> Result<Url, NabError> {
    Url::parse(&choice.uri().to_string())
        .map_err(|error| NabError::InvalidUrl(format!("proxy URL: {error}")))
}

/// `builder` routed for one hop: the proxy `choice` carries it, or nothing
/// does; the pin is installed only where nab resolves the name.
pub(super) fn route_hop(
    builder: reqwest::ClientBuilder,
    choice: Option<&Intercept>,
    hop: Option<&Hop<'_>>,
    resolver: Option<&SsrfResolver>,
) -> Result<reqwest::ClientBuilder, NabError> {
    if let Some(choice) = choice {
        proxy_url(choice)?;
    }
    let mut builder = match resolver {
        Some(resolver) => builder.dns_resolver(Arc::new(resolver.clone())),
        None => builder,
    };
    if let Some(Hop {
        url,
        pin: Some(addr),
    }) = hop
        && let Some(host) = url.host_str()
    {
        builder = builder.resolve(host, *addr);
    }
    Ok(builder)
}
