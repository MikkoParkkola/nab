//! The proxy a hop client uses is decided once, from one value (MIK-11415
//! PROXY.13). A client carries a snapshot of its proxy routing; every hop and
//! twin client built from it gets `no_proxy()` first and then only the proxy
//! chosen for that URL, so reqwest never reads the environment again and nab
//! compares against the very proxy that carries the hop.

use std::net::SocketAddr;
use std::sync::Arc;

use hyper_util::client::proxy::matcher::{Intercept, Matcher};
use url::Url;

use super::{SsrfResolver, client_resolves};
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

/// The URL schemes a proxy may have.
const PROXY_SCHEMES: [&str; 6] = ["http", "https", "socks4", "socks4a", "socks5", "socks5h"];

fn is_socks(scheme: &str) -> bool {
    scheme.starts_with("socks")
}

/// nab's one parse of an explicit proxy string, as reqwest reads it: a string
/// with no scheme or no host (`proxy.test:3128`) is an `http` proxy, and a
/// socks proxy with no port gets 1080.
fn parse_proxy(raw: &str) -> Result<Url, NabError> {
    let bad = |why: &str| NabError::InvalidUrl(format!("proxy URL: {why}"));
    let mut url = match Url::parse(raw) {
        Ok(url) if url.has_host() => url,
        _ => Url::parse(&format!("http://{raw}")).map_err(|error| bad(&error.to_string()))?,
    };
    if !PROXY_SCHEMES.contains(&url.scheme()) {
        return Err(bad("unsupported scheme"));
    }
    if is_socks(url.scheme()) && url.port().is_none() {
        url.set_port(Some(1080))
            .map_err(|()| bad("no port can be set"))?;
    }
    Ok(url)
}

/// The snapshot of a client whose proxy is the explicit URL `raw`.
pub(super) fn explicit_snapshot(raw: &str) -> Result<ProxySnapshot, NabError> {
    let url = parse_proxy(raw)?;
    Ok(Some(Arc::new(Matcher::builder().all(url.as_str()).build())))
}

/// Whether a request through the explicit proxy `raw` is dialled at the
/// address nab pins, judged on the same snapshot the client routes from. A
/// proxy string that does not parse is a proxy that resolves (fail closed).
pub(super) fn explicit_pins(raw: &str) -> bool {
    let Ok(source) = explicit_snapshot(raw) else {
        return false;
    };
    let probe = Url::parse("http://probe.invalid/").expect("a fixed URL");
    choice_pins(hop_proxy(&source, &probe).as_ref())
}

/// The snapshot of a client that follows the environment's proxy settings,
/// read once.
pub(super) fn environment_snapshot() -> ProxySnapshot {
    Some(Arc::new(Matcher::from_system()))
}

/// The proxy of `matcher` that carries a request to `url`, if one does. The
/// only place a URL is turned into a lookup in a matcher.
pub(super) fn carrying(matcher: &Matcher, url: &Url) -> Option<Intercept> {
    let uri = url.as_str().parse::<http::Uri>().ok()?;
    matcher.intercept(&uri)
}

/// The one proxy that carries a request to `url` on a client with this
/// snapshot.
pub(super) fn hop_proxy(source: &ProxySnapshot, url: &Url) -> Option<Intercept> {
    carrying(source.as_ref()?, url)
}

/// Whether a request carried by `choice` (or by no proxy) is dialled at the
/// address nab pins: with no proxy, or a proxy that leaves name resolution to
/// the client (socks4, socks5). Any other proxy resolves the name itself. The
/// one predicate every pin decision uses: approval, the hop client's routing
/// and the connection message.
pub(super) fn choice_pins(choice: Option<&Intercept>) -> bool {
    choice.is_none_or(|choice| client_resolves(choice.uri().scheme_str()))
}

/// Every `%` as `%25`: the matcher decodes the userinfo of a proxy URL once
/// more, and the `url` crate's setters leave a `%` as it is.
fn escape_percent(value: &str) -> String {
    value.replace('%', "%25")
}

/// The proxy URL reqwest is given for `choice`: one `Url`, with the
/// credentials a SOCKS proxy takes only as userinfo.
pub(super) fn proxy_url(choice: &Intercept) -> Result<Url, NabError> {
    let bad = |why: String| NabError::InvalidUrl(format!("proxy URL: {why}"));
    let mut url = Url::parse(&choice.uri().to_string()).map_err(|error| bad(error.to_string()))?;
    if is_socks(url.scheme()) && url.port().is_none() {
        // The SOCKS default (RFC 1928, curl), as reqwest uses for an explicit
        // proxy; the HTTP connector would otherwise dial port 80 (PROXY.14).
        url.set_port(Some(1080))
            .map_err(|()| bad("no port".to_owned()))?;
    }
    if let Some((user, password)) = choice.raw_auth() {
        url.set_username(&escape_percent(user))
            .map_err(|()| bad("no username".to_owned()))?;
        url.set_password(Some(&escape_percent(password)))
            .map_err(|()| bad("no password".to_owned()))?;
    }
    Ok(url)
}

/// An error from building a proxy, without the URL reqwest may have put in
/// it: the proxy URL can hold credentials (MIK-11395 S6c).
pub(super) fn proxy_error(error: reqwest::Error) -> NabError {
    NabError::InvalidUrl(format!("proxy URL: {}", error.without_url()))
}

/// A host as the override and the exemption key it: ASCII-lowercase, one
/// trailing dot dropped.
fn host_key(host: &str) -> String {
    host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase()
}

/// The one name a hop client's resolver resolves without the policy: the
/// host of the proxy that carries the hop, none for a hop no proxy carries.
pub(super) fn exempt_host(choice: Option<&Intercept>) -> Result<Option<String>, NabError> {
    let Some(choice) = choice else {
        return Ok(None);
    };
    Ok(proxy_url(choice)?.host_str().map(str::to_owned))
}

/// `builder` routed for one hop. Reqwest never reads the environment for it
/// (`no_proxy()` first); the proxy `choice` carries the hop, or none does.
/// The pin is installed only where nab resolves the name: with no proxy, or a
/// socks4/socks5 proxy that leaves it to the client, where a destination
/// named like the proxy is refused because the override would also answer the
/// proxy's own name. The guard's `resolver` is installed with the proxy's
/// host ([`exempt_host`]) as its one exemption.
pub(super) fn route_hop(
    builder: reqwest::ClientBuilder,
    choice: Option<&Intercept>,
    hop: Option<&Hop<'_>>,
    resolver: Option<&SsrfResolver>,
) -> Result<reqwest::ClientBuilder, NabError> {
    let mut builder = builder.no_proxy();
    let dest = hop.and_then(|hop| hop.url.host_str());
    let pin = hop.and_then(|hop| hop.pin);
    let pinnable = choice_pins(choice);
    let proxy_host = exempt_host(choice)?;
    if let Some(choice) = choice {
        let mut proxy = reqwest::Proxy::all(proxy_url(choice)?).map_err(proxy_error)?;
        if let Some(header) = choice.basic_auth() {
            proxy = proxy.custom_http_auth(header.clone());
        }
        builder = builder.proxy(proxy);
        if pinnable
            && let (Some(dest), Some(host)) = (dest, proxy_host.as_deref())
            && host_key(dest) == host_key(host)
        {
            return Err(NabError::SsrfBlocked(format!(
                "refused to send to {dest} on this proxy route"
            )));
        }
    }
    if let Some(resolver) = resolver {
        builder = builder.dns_resolver(Arc::new(resolver.exempting(proxy_host.as_deref())));
    }
    if pinnable && let (Some(addr), Some(dest)) = (pin, dest) {
        builder = builder.resolve(dest, addr);
    }
    Ok(builder)
}
