// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! High-Performance HTTP Client
//!
//! Features:
//! - HTTP/2 multiplexing (100 concurrent streams per connection)
//! - TLS 1.3 with session resumption
//! - Brotli, Zstd, Gzip compression (auto-negotiated)
//! - DNS caching + Happy Eyeballs (IPv4/IPv6 racing)
//! - Connection pooling with keep-alive
//! - Realistic browser fingerprinting
//! - SSRF protection with DNS pinning and per-hop redirect validation
//! - Configurable response body size cap (default 10 MB)
//! - Cloudflare `text/markdown` support via `Accept` header

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use bytes::Bytes;
use reqwest::cookie::CookieStore as _;
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, COOKIE, HeaderMap,
    ORIGIN, PROXY_AUTHORIZATION, REFERER,
};
use reqwest::{Client, Method, Response, StatusCode};
use tokio::sync::RwLock;
use tracing::{debug, info, instrument, warn};
use url::Url;

use crate::fingerprint::{BrowserProfile, random_profile};
use crate::ssrf::{self, DEFAULT_MAX_BODY_SIZE, DEFAULT_MAX_REDIRECTS, SsrfPolicy};

#[cfg(test)]
mod lookup_tests;

#[cfg(test)]
mod proxy_lookup_tests;

#[cfg(test)]
mod capped_read_tests;

#[cfg(test)]
mod json_read_tests;

mod proxy_route;
use proxy_route::{
    Hop, ProxySnapshot, carrying, choice_pins, environment_snapshot, explicit_host, explicit_pins,
    explicit_snapshot, hop_proxy, route_hop,
};

#[cfg(test)]
mod proxy_route_tests;

#[cfg(test)]
mod proxy_exemption_tests;

#[cfg(test)]
mod suffix_jar_tests;

#[cfg(test)]
mod negotiating_lookup_tests;

mod blocking_read;
pub(crate) use blocking_read::read_text_capped_blocking;

mod hop_tuning;
pub(crate) use hop_tuning::HopTuning;
use hop_tuning::without_expected;

#[cfg(test)]
mod blocking_read_tests;

/// `SOCKS5h` proxy URL for the Tor anonymity network.
///
/// The `socks5h` scheme routes DNS through the proxy, preventing leaks to the
/// local resolver that would reveal the destination to the ISP.
pub const TOR_PROXY_URL: &str = "socks5h://127.0.0.1:9050";

#[cfg(test)]
mod tor_tests;

/// HTTP client with all acceleration features
pub struct AcceleratedClient {
    client: Client,
    /// Client with redirects disabled, used by `fetch_safe` for manual redirect handling.
    no_redirect_client: Client,
    profile: Arc<RwLock<BrowserProfile>>,
    safe_client_config: Option<TransportSpec>,
    /// The guard of every checking client, stored here and nowhere else for
    /// the checks: the policy, the name classification and the names of the
    /// client's proxies. `None` means no constructor gave this client a guard;
    /// the request policy the checked loop validates is separate and applies
    /// either way. (The transport spec keeps its own copy only to build
    /// clients with the guard's resolver and redirect policy.)
    guard: Option<SsrfGuard>,
    /// The cookie store of `client`, when this type built `client` itself or
    /// took it from a session; a client passed in alone keeps its own store,
    /// which is opaque here.
    cookies: Option<Arc<dyn reqwest::cookie::CookieStore>>,
    /// The same jar as `cookies`, as the concrete type the hop clients of a
    /// checked read can take, for a client nab built itself; none for a named
    /// session or a client passed in. A site rule read sends every hop with it,
    /// so its cookies are chosen per hop and kept as each response arrives.
    own_jar: Option<Arc<reqwest::cookie::Jar>>,
    /// Whether nab built this client's network path itself and so can send a
    /// password or OTP on a path it controls.
    secret_twin: SecretTwin,
    /// Whether the client that carries each redirect hop is one the caller
    /// supplied (`from_clients*`): its default headers are invisible to nab.
    callers_hop_client: bool,
    /// Whether the main client follows redirects. A client built to follow
    /// none ([`Self::new_no_redirect`], a guarded client with
    /// [`Redirects::NoFollow`]) keeps that choice for every request made on its
    /// behalf, including a hand-made continuation.
    follows_redirects: bool,
    /// Test seam: the approval every hop of a credential continuation gets
    /// instead of the SSRF policy's (a fixture's own loopback socket).
    #[cfg(test)]
    fixture_hops: Option<HopApprover>,
}

/// Whether a client may carry credentials. A client nab built, or a named
/// session's, has a transport, cookie store and redirect policy nab knows,
/// and can build a redirect-free twin on the same network path for the
/// credential POST; one made from reqwest clients the caller supplied does
/// not, and so refuses.
#[derive(Clone)]
enum SecretTwin {
    /// Built by nab, or from a named session.
    Built(SecretPost),
    /// Made from reqwest clients the caller supplied.
    Opaque,
}

/// Builds a redirect-free client for a credential POST on the same network
/// path, cookie store and TLS as the main client, for one destination `Url`;
/// the optional address is one the SSRF policy approved and the client is
/// pinned to.
type TwinFactory = Arc<dyn Fn(&Url, Option<SocketAddr>) -> Result<Client> + Send + Sync>;

/// Approves a credential destination under the SSRF policy and returns the
/// address it resolved to; the lookup, when given, holds the answer for the
/// name, prepared off the async runtime (see [`PreLookup`]).
type HopApprover = Arc<
    dyn Fn(&Url, Option<&PreLookup>) -> std::result::Result<SocketAddr, crate::error::NabError>
        + Send
        + Sync,
>;

/// Test support: `other`, except that the exact socket `allowed` (a fixture's
/// own loopback address, IPv4 or IPv6, matched on the typed IP literal of the
/// URL and its effective port) is approved and the request goes to it. Every
/// other destination is decided by `other`.
#[cfg(test)]
fn admitting_socket(allowed: SocketAddr, other: HopApprover) -> HopApprover {
    Arc::new(move |url: &Url, lookup: Option<&PreLookup>| {
        let ip = match url.host() {
            Some(url::Host::Ipv4(ip)) => Some(std::net::IpAddr::V4(ip)),
            Some(url::Host::Ipv6(ip)) => Some(std::net::IpAddr::V6(ip)),
            _ => None,
        };
        if ip == Some(allowed.ip()) && url.port_or_known_default() == Some(allowed.port()) {
            return Ok(allowed);
        }
        other(url, lookup)
    })
}

/// A named session's approval of `url` under `policy`: on the prepared
/// answer when there is one, else on a lookup made here.
fn session_approval(
    url: &Url,
    policy: &SsrfPolicy,
    lookup: Option<&PreLookup>,
) -> std::result::Result<SocketAddr, crate::error::NabError> {
    match lookup {
        Some(pre) => {
            validate_redirect_target_and_pin_with_lookup(url, policy, |h, p| pre.take(h, p))
        }
        None => validate_redirect_target_and_pin_with_policy(url, policy),
    }
}

/// What a credential request adds to a client's own guard: each destination
/// is approved under the SSRF policy, and pinned to the approved address when
/// nab resolves it (not when a proxy or Tor does).
#[derive(Clone)]
pub(crate) struct HopGuard {
    /// The client's guard: the policy, the name classification and the names
    /// of its proxies come from it, not from copies.
    guard: SsrfGuard,
    /// Test seam: the approval used instead of the guard's own.
    approve_override: Option<HopApprover>,
}

impl HopGuard {
    /// The guard of a credential request on a client whose own requests
    /// `guard` checks: the same policy and the same name classification, never
    /// a second decision about what a hop is. The only constructor.
    fn from_guard(guard: &SsrfGuard) -> Self {
        Self {
            guard: guard.clone(),
            approve_override: None,
        }
    }

    /// The approval of `url`: a name nab looks up is judged on a prepared
    /// answer or a lookup made here; where the connection is not pinned to an
    /// answer of ours (Tor, or a proxy that resolves the name itself) only the
    /// scheme and an IP-literal host are checked and no name is looked up.
    fn approve(
        &self,
        url: &Url,
        lookup: Option<&PreLookup>,
    ) -> std::result::Result<SocketAddr, crate::error::NabError> {
        if let Some(approve) = &self.approve_override {
            return approve(url, lookup);
        }
        if !self.pins(url) {
            return literals_only(url, &self.guard.policy);
        }
        session_approval(url, &self.guard.policy, lookup)
    }

    /// Refuses the name of one of this client's own proxies.
    fn refuse_proxy_name(&self, url: &Url) -> std::result::Result<(), crate::error::NabError> {
        self.guard.refuse_proxy_name(url)
    }

    /// Whether this machine looks the name of `url` up, and the request then
    /// connects to the address that lookup found. Through Tor, or a proxy
    /// that resolves the name itself, the answer would decide nothing and the
    /// lookup would tell the local resolver which site is being fetched.
    fn pins(&self, url: &Url) -> bool {
        self.guard.names.pins(url)
    }
}

/// The pieces the credential POST loop needs from a client.
#[derive(Clone)]
pub(crate) struct SecretPost {
    build: TwinFactory,
    guard: Option<HopGuard>,
}

impl SecretPost {
    /// A redirect-free client for one request to `url`; `pinned` fixes the
    /// host to the approved address.
    pub(crate) fn client(&self, url: &Url, pinned: Option<SocketAddr>) -> Result<Client> {
        (self.build)(url, pinned)
    }

    /// Whether this client looks the name of `url` up, so it is prepared
    /// before the approval.
    fn looks_names_up(&self, url: &Url) -> bool {
        self.guard.as_ref().is_some_and(|guard| guard.pins(url))
    }

    /// The one hop approval of a credential request, in one order: a proxy's
    /// own name is refused first, then the lookup is prepared (only where nab
    /// resolves names), then the destination is approved. Returns the address
    /// to pin the request to, unless a proxy carries it. Every hop of the
    /// credential POST loop and the first URL of a credential client go
    /// through here, so no caller orders the three steps itself.
    pub(crate) async fn admit_hop(
        &self,
        url: &Url,
        lookup: &PreLookup,
    ) -> std::result::Result<Option<SocketAddr>, crate::error::NabError> {
        if let Some(guard) = &self.guard {
            guard.refuse_proxy_name(url)?;
        }
        if self.looks_names_up(url) {
            lookup.prepare(url).await;
        }
        self.approve_with(url, Some(lookup))
    }

    /// Approve `url` under the SSRF policy, if this client has one, on the
    /// answer `lookup` prepared for the name. The address to pin the request
    /// to is returned unless a proxy carries it.
    fn approve_with(
        &self,
        url: &Url,
        lookup: Option<&PreLookup>,
    ) -> std::result::Result<Option<SocketAddr>, crate::error::NabError> {
        let Some(guard) = &self.guard else {
            return Ok(None);
        };
        let addr = guard.approve(url, lookup)?;
        Ok(guard.pins(url).then_some(addr))
    }
}

/// Whether a guarded client follows redirects ([`AcceleratedClient::new_guarded`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redirects {
    /// Follow redirects, checking every hop.
    Follow,
    /// Do not follow redirects.
    NoFollow,
}

/// How a guarded client reaches the network ([`AcceleratedClient::new_guarded`]).
///
/// A proxy you configured is trusted to vet the addresses it connects to, and
/// what nab checks depends on who resolves the name:
///
/// - A direct connection (and an environment name no proxy carries): the
///   guard's resolver vets the address that is dialled. So does every hop and
///   the first URL for scheme and IP literal. A configured proxy's own name
///   is refused wherever nab checks a URL itself: `check_url`, the first URL
///   and every hop of `request_safe`, each redirect callback, the site rule
///   providers' sends and the Google export; not on the plain calls below.
/// - A `socks4://` or `socks5://` proxy (the client resolves the destination):
///   a `request_safe` hop and a `credential_client` or negotiating credential
///   client request are sent to the address nab approved, with no second
///   lookup; a hop to the proxy's own name is refused. Other requests have the
///   name of their first URL and of each hop looked up here: a check of that
///   answer, no pin. The plain calls (`fetch`, `fetch_text`, `inner`) check and
///   pin their first URL not at all on this route, though a redirect they
///   follow still goes through the client's redirect callback; untrusted URLs
///   belong on `request_safe`.
///
///   Through `socks4://` or `socks5://` this machine looks the name up, so the
///   connection a redirect that reqwest follows by itself (a plain call, or a
///   request not sent on `request_safe` or a credential client) opens may not
///   go to the address that was checked. Such a redirect is still followed,
///   after the scheme and IP-literal check and the advisory lookup. With
///   `socks5h://` or `socks4a://` the proxy looks the name up and the limit
///   does not arise.
/// - A proxy that resolves the name itself (`http://`, `https://`,
///   `socks5h://`, `socks4a://`): the first URL and each hop get the scheme and
///   IP-literal screening only. The proxy decides what the name means and nab
///   cannot see where it dials, so such a proxy must enforce the destination
///   policy itself. Two consequences of choosing such a proxy: the name of
///   the site never goes to this machine's resolver, and nab's own
///   private-address check does not apply to the name, only to an IP literal
///   and the URL scheme.
/// - A plain request's first URL is checked only on request, with
///   [`AcceleratedClient::check_url`], under the same rules. A
///   [`Route::Tor`] client resolves no name here.
///
/// If you serve untrusted URLs behind an internal proxy, filter at the proxy,
/// to the same destination policy: no private, loopback or link-local
/// addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// Straight to the destination, whatever the environment says: the client
    /// resolves names itself, so its resolver vets every connection.
    Direct,
    /// What the environment says: the proxy named by `HTTPS_PROXY`,
    /// `HTTP_PROXY` or `ALL_PROXY` for the URLs it carries (`NO_PROXY`
    /// decides, per URL, as for any client), a direct connection for the
    /// rest. A name a proxy carries follows that proxy's scheme (see
    /// [`Route`]); every other name is vetted by the client's resolver.
    Environment,
    /// Via this proxy, which follows its URL scheme (see [`Route`]). Pinning
    /// to the approved address covers a `request_safe` hop and a
    /// `credential_client` or negotiating credential client request through
    /// `socks4://` or `socks5://`, and nothing else: not a plain
    /// request. Where the first URL matters for those, the caller runs
    /// [`AcceleratedClient::check_url`].
    Proxy(String),
    /// Through Tor ([`TOR_PROXY_URL`]), which resolves names remotely by
    /// design: only a URL's scheme and an IP-literal host can be checked.
    Tor,
}

/// The DNS lookup a guarded client resolves names with, in tests.
#[cfg(test)]
pub(crate) type GuardLookup = Arc<dyn Fn(&str) -> Vec<SocketAddr> + Send + Sync>;

/// Resolves a name and refuses it unless every answer passes the SSRF policy,
/// so a connection can only go to an address the policy approved: the checked
/// answer is the one connected to (MIK-11358).
#[derive(Clone)]
struct SsrfResolver {
    policy: SsrfPolicy,
    /// Names resolved without the policy: the proxies the environment names,
    /// which the user chose and which may sit on a private address.
    exempt: Vec<String>,
    /// Test seam: the lookup to use instead of the system resolver.
    #[cfg(test)]
    lookup: Option<GuardLookup>,
    /// Test seam: answers (a fixture's own socket) exempt from the policy.
    #[cfg(test)]
    admit: Vec<SocketAddr>,
}

impl SsrfResolver {
    /// Whether `host` is one of the exempt proxy names, ignoring letter case
    /// and one trailing dot. Only for refusing a destination named like a
    /// proxy: [`reqwest::dns::Resolve::resolve`] below keeps its exact,
    /// case-insensitive exemption, so this never exempts a name.
    fn names_a_proxy(&self, host: &str) -> bool {
        let bare = |name: &str| name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase();
        let host = bare(host);
        self.exempt.iter().any(|proxy| bare(proxy) == host)
    }
}

impl reqwest::dns::Resolve for SsrfResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let policy = self.policy.clone();
        let host = name.as_str().to_owned();
        let exempt = self
            .exempt
            .iter()
            .any(|proxy| proxy.eq_ignore_ascii_case(&host));
        #[cfg(test)]
        let lookup = self.lookup.clone();
        #[cfg(test)]
        let admit = self.admit.clone();
        Box::pin(async move {
            #[cfg(test)]
            let found = lookup.map(|lookup| lookup(&host));
            #[cfg(not(test))]
            let found: Option<Vec<SocketAddr>> = None;
            let answers: Vec<SocketAddr> = match found {
                Some(answers) => answers,
                None => tokio::net::lookup_host((host.as_str(), 0)).await?.collect(),
            };
            if exempt {
                return Ok::<reqwest::dns::Addrs, Box<dyn std::error::Error + Send + Sync>>(
                    Box::new(answers.into_iter()),
                );
            }
            #[cfg(test)]
            let unchecked: Vec<SocketAddr> = answers
                .iter()
                .filter(|answer| !admit.contains(answer))
                .copied()
                .collect();
            #[cfg(not(test))]
            let unchecked = answers.clone();
            if answers.is_empty() || !unchecked.is_empty() {
                ssrf::check_every_answer(&host, &unchecked, &policy)?;
            }
            Ok::<reqwest::dns::Addrs, Box<dyn std::error::Error + Send + Sync>>(Box::new(
                answers.into_iter(),
            ))
        })
    }
}

/// How a guarded client vets the names of the URLs it sends to.
#[derive(Clone)]
enum NameCheck {
    /// The client's resolver vets every name (a direct connection).
    Resolver,
    /// A proxy resolves every name itself (`http`, `https`, `socks5h`,
    /// `socks4a`): no name is looked up here, only the scheme and an IP
    /// literal are checked.
    ResolveHere,
    /// A SOCKS proxy that leaves name resolution to the client (`socks4`,
    /// `socks5`): the name is resolved here for the check, and the connection
    /// is pinned to that answer, so the connector asks the proxy for the
    /// address nab approved and looks nothing up again (MIK-11415).
    ResolveHerePinned,
    /// Tor resolves names remotely: only literals and schemes are checked.
    LiteralsOnly,
    /// The environment's proxy carries the URLs this matcher says (`NO_PROXY`
    /// included): a name it carries follows that proxy's scheme as the
    /// variants above do (looked up here only for `socks4`, `socks5`); the
    /// rest are vetted by the resolver.
    Environment(Arc<hyper_util::client::proxy::matcher::Matcher>),
}

impl NameCheck {
    /// The matcher the environment's proxies are classified with, when this
    /// route is the environment: the one value a client's snapshot shares
    /// with its guard.
    fn environment_matcher(&self) -> ProxySnapshot {
        match self {
            Self::Environment(matcher) => Some(Arc::clone(matcher)),
            _ => None,
        }
    }
    /// Whether the name of `url` is checked here, by resolving it, rather
    /// than by the client's resolver.
    fn resolves_here(&self, url: &Url) -> bool {
        match self {
            Self::Resolver | Self::LiteralsOnly => false,
            Self::ResolveHere | Self::ResolveHerePinned => true,
            Self::Environment(matcher) => carrying(matcher, url).is_some(),
        }
    }

    /// Whether the client's resolver sees the names it connects to.
    fn resolver_applies(&self) -> bool {
        matches!(self, Self::Resolver | Self::Environment(_))
    }

    /// Whether a request to `url` connects to the address nab approved for
    /// it, so it may be pinned there: a direct connection, not one a proxy or
    /// Tor resolves for itself. A URL the matcher cannot read counts as
    /// direct: a pin is the stricter answer.
    fn pins(&self, url: &Url) -> bool {
        match self {
            Self::Resolver | Self::ResolveHerePinned => true,
            Self::ResolveHere | Self::LiteralsOnly => false,
            // A URL the proxy carries is pinned only when that proxy leaves
            // name resolution to the client; one it does not carry is a
            // direct connection, pinned.
            Self::Environment(matcher) => choice_pins(carrying(matcher, url).as_ref()),
        }
    }
}

/// Whether a proxy of this URL scheme leaves name resolution to the client
/// (`socks4`, `socks5`: reqwest resolves the destination and sends the
/// address), so the answer nab approved can be pinned. Any other scheme (and
/// none) has the proxy resolve the name itself.
fn client_resolves(proxy_scheme: Option<&str>) -> bool {
    matches!(proxy_scheme, Some("socks4" | "socks5"))
}

/// How an explicit proxy's URL says names are resolved: see
/// [`client_resolves`]; a URL that does not parse has the proxy resolve (fail
/// closed).
fn proxy_names(proxy_url: &str) -> NameCheck {
    if explicit_pins(proxy_url) {
        NameCheck::ResolveHerePinned
    } else {
        NameCheck::ResolveHere
    }
}

/// The environment variables a proxy is read from, in the order they apply.
const PROXY_ENV_VARS: [&str; 6] = [
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "https_proxy",
    "http_proxy",
    "all_proxy",
];

/// The first proxy environment variable that is set to something.
///
/// A copy of `proxy_env_var` in `src/cmd/fetch.rs`: the CLI and the library are
/// separate crates and no public item carries it across. Edit both together.
#[cfg(feature = "browser")]
pub(crate) fn proxy_env_var() -> Option<&'static str> {
    PROXY_ENV_VARS
        .iter()
        .copied()
        .find(|name| std::env::var(name).is_ok_and(|value| !value.trim().is_empty()))
}

/// The host of one proxy URL as the environment or a caller writes it
/// (`host:port` without a scheme is read as `http://host:port`).
fn proxy_host_of(value: &str) -> Option<String> {
    let value = value.trim();
    let url = if value.contains("://") {
        value.to_owned()
    } else {
        format!("http://{value}")
    };
    Url::parse(&url).ok()?.host_str().map(str::to_owned)
}

/// The hosts of the proxies the environment names.
fn environment_proxy_hosts() -> Vec<String> {
    PROXY_ENV_VARS
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .filter_map(|value| proxy_host_of(&value))
        .collect()
}

/// Whether a redirect hop leaves https for http.
pub(crate) fn is_https_to_http(previous: &Url, next: &Url) -> bool {
    previous.scheme() == "https" && next.scheme() == "http"
}

/// Which client sends the hops of a checked request: the browser-like client
/// every nab client has, or the one that negotiates the HTTP version (a rule
/// with `client = "standard"`). Private plumbing, never a public option.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HopTransport {
    Browser,
    Negotiated,
}

/// What a guarded client does with a redirect hop from https to http.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Downgrade {
    /// Follow it (the hop check still applies).
    Follow,
    /// Refuse it (a client whose requests carry a browser cookie).
    Refuse,
}

/// The SSRF guard a client is built with: the resolver that vets every
/// connection and the check on every redirect hop.
#[derive(Clone)]
pub(crate) struct SsrfGuard {
    policy: SsrfPolicy,
    resolver: Arc<SsrfResolver>,
    names: NameCheck,
}

impl SsrfGuard {
    /// Test support: a deny-all guard whose resolver exempts `names` (as the
    /// environment's proxy hosts are), on a route where nab looks a carried
    /// name up.
    #[cfg(test)]
    pub(crate) fn exempting_for_test(names: &[&str]) -> Self {
        let policy = SsrfPolicy::deny_all();
        Self {
            policy: policy.clone(),
            resolver: Arc::new(SsrfResolver {
                policy,
                exempt: names.iter().map(|name| (*name).to_owned()).collect(),
                lookup: None,
                admit: Vec::new(),
            }),
            names: NameCheck::ResolveHere,
        }
    }
    pub(crate) fn new(policy: SsrfPolicy, route: &Route) -> Self {
        let (names, exempt) = match route {
            Route::Direct => (NameCheck::Resolver, Vec::new()),
            Route::Environment => (
                NameCheck::Environment(Arc::new(
                    hyper_util::client::proxy::matcher::Matcher::from_system(),
                )),
                environment_proxy_hosts(),
            ),
            // The explicit proxy's own name is refused as a destination like
            // the environment's: its host is in the set the guard refuses from.
            // The resolver is not installed on this route (the proxy is
            // dialled by the client's own lookup), so nothing is exempted
            // at dial that was not before.
            Route::Proxy(url) => (proxy_names(url), explicit_host(url).into_iter().collect()),
            Route::Tor => (NameCheck::LiteralsOnly, Vec::new()),
        };
        let resolver = Arc::new(SsrfResolver {
            policy: policy.clone(),
            exempt,
            #[cfg(test)]
            lookup: None,
            #[cfg(test)]
            admit: Vec::new(),
        });
        Self {
            policy,
            resolver,
            names,
        }
    }

    /// Checks one URL a request is about to go to, or follow a redirect to
    /// (the first URL, and each hop from inside reqwest's synchronous redirect
    /// callback, which cannot await).
    ///
    /// A name that is a configured proxy's own is refused: the resolver
    /// exempts it from the address policy because it is the proxy's, and no
    /// destination may use that exemption. Then a name is looked up here only
    /// where this client resolves it (a direct route, `socks4`, `socks5`).
    /// Where a proxy resolves the name itself (`http`, `https`, `socks5h`,
    /// `socks4a`) a lookup would decide nothing, so the URL gets the scheme
    /// and IP-literal checks only and the caller's thread is never blocked on
    /// DNS (MIK-11415).
    pub(crate) fn check_hop(&self, url: &Url) -> std::result::Result<(), crate::error::NabError> {
        self.refuse_proxy_name(url)?;
        let look_up = self.names.resolves_here(url) && self.names.pins(url);
        check_redirect_hop(url, &self.policy, look_up)
    }

    /// The part of [`Self::check_hop`] that needs no lookup: a proxy's own
    /// name is refused, then the scheme and an IP-literal host are checked. For
    /// a caller that sends many first URLs from async code with the guard's
    /// clients (a stream's playlist and segments): the name itself is vetted
    /// by the clients' resolver where this machine resolves it.
    pub(crate) fn check_literals(
        &self,
        url: &Url,
    ) -> std::result::Result<(), crate::error::NabError> {
        self.refuse_proxy_name(url)?;
        check_redirect_hop(url, &self.policy, false)
    }

    /// Refuses `url` when its host is the name of a proxy the resolver
    /// exempts. Letter case and a trailing dot are ignored here, on the
    /// refusing side only; the resolver's own exemption is not widened by it.
    pub(crate) fn refuse_proxy_name(
        &self,
        url: &Url,
    ) -> std::result::Result<(), crate::error::NabError> {
        if let Some(url::Host::Domain(host)) = url.host()
            && self.resolver.names_a_proxy(host)
        {
            return Err(crate::error::NabError::SsrfBlocked(format!(
                "refused: {host} is the name of a configured proxy; to reach that host itself, use its IP address (the address policy still applies)"
            )));
        }
        Ok(())
    }

    /// The redirect policy of a client that follows up to `max` hops: `max`
    /// redirects are followed and the next is refused, as `Policy::limited(max)`
    /// does, with each hop checked first.
    fn redirect(&self, max: usize) -> reqwest::redirect::Policy {
        self.redirect_with(max, Downgrade::Follow)
    }

    /// As [`Self::redirect`]; `downgrade` says what to do with a hop from
    /// https to http, after the limit and the hop check have passed.
    fn redirect_with(&self, max: usize, downgrade: Downgrade) -> reqwest::redirect::Policy {
        let guard = self.clone();
        reqwest::redirect::Policy::custom(move |attempt| {
            // `previous` holds the initial URL and each redirect target
            // already followed, so this is redirect number `previous().len()`;
            // it is refused once that passes `max`, as `Policy::limited` does.
            if attempt.previous().len() > max {
                return attempt.error("too many redirects");
            }
            if let Err(error) = guard.check_hop(attempt.url()) {
                return attempt.error(error);
            }
            let refused = downgrade == Downgrade::Refuse
                && attempt
                    .previous()
                    .last()
                    .is_some_and(|previous| is_https_to_http(previous, attempt.url()));
            if refused {
                return attempt.error(
                    "refused a redirect from https to http: this stream uses a login cookie, and nab does not follow it to an unencrypted address",
                );
            }
            attempt.follow()
        })
    }

    /// `builder` guarded for a client that follows up to `max` redirects: the
    /// guard's resolver, and the hop check on every redirect.
    pub(crate) fn guarded(
        &self,
        builder: reqwest::ClientBuilder,
        max: usize,
    ) -> reqwest::ClientBuilder {
        self.apply(builder).redirect(self.redirect(max))
    }

    /// As [`Self::guarded`], and a hop from https to http is refused after the
    /// hop check passes. For a client whose requests carry a browser cookie:
    /// the HTTP client drops `Cookie` only when the host or port changes, so
    /// a same-host, same-port downgrade would send it in cleartext.
    pub(crate) fn guarded_refusing_downgrade(
        &self,
        builder: reqwest::ClientBuilder,
        max: usize,
    ) -> reqwest::ClientBuilder {
        self.apply(builder)
            .redirect(self.redirect_with(max, Downgrade::Refuse))
    }

    /// Checks the first URL a request is about to go to, for a clear early
    /// error (the redirect check and the resolver cover what follows). Only
    /// tests call it now: the HTTP/3 probe goes through the checked loop.
    #[cfg(test)]
    pub(crate) fn check_url_str(&self, url: &str) -> Result<()> {
        let url: Url = url
            .parse()
            .map_err(|e| anyhow::anyhow!("Invalid URL: {e}"))?;
        self.check_hop(&url)?;
        Ok(())
    }

    /// The guard's resolver where the client resolves names, for a hop client:
    /// it carries the guard's whole exemption list as the guard holds it.
    fn hop_resolver(&self) -> Option<&SsrfResolver> {
        self.names.resolver_applies().then_some(&*self.resolver)
    }

    /// The guard's resolver on `builder`, where the client resolves names.
    pub(crate) fn apply(&self, builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        if self.names.resolver_applies() {
            builder.dns_resolver(Arc::clone(&self.resolver))
        } else {
            builder
        }
    }
}

/// Checks one URL: an http(s) scheme, and an address the policy allows. An
/// IP-literal host is checked here, since it needs no lookup. A name is looked
/// up here only when `resolve_names` is true, which [`SsrfGuard::check_hop`]
/// asks for only where the client resolves the name (the first URL and every
/// redirect hop alike). When it is false, the name is left to whoever
/// resolves it at connection time: the guard's resolver, or the proxy.
pub(crate) fn check_redirect_hop(
    url: &Url,
    policy: &SsrfPolicy,
    resolve_names: bool,
) -> std::result::Result<(), crate::error::NabError> {
    match url.scheme() {
        "http" | "https" => {}
        scheme => {
            return Err(crate::error::NabError::SsrfBlocked(format!(
                "disallowed redirect scheme '{scheme}'"
            )));
        }
    }
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ssrf::validate_ip_with_policy(ip.into(), policy),
        Some(url::Host::Ipv6(ip)) => ssrf::validate_ip_with_policy(ip.into(), policy),
        Some(url::Host::Domain(_)) if resolve_names => {
            ssrf::validate_url_with_policy(url, policy).map(|_| ())
        }
        Some(url::Host::Domain(_)) => Ok(()),
        None => Err(crate::error::NabError::InvalidUrl(format!(
            "URL has no host: {url}"
        ))),
    }
}

/// Returns a reqwest `ClientBuilder` with common acceleration settings applied.
///
/// Does NOT set redirect policy - callers must set that themselves.
#[derive(Clone, Copy)]
enum TransportMode {
    Http2Adaptive,
    Http1Only,
}

/// What it takes to build a client on one network path: the headers, the
/// HTTP transport and an optional proxy. Every client this type builds for a
/// path, the main one and any twin, comes from [`Self::build`], so a twin
/// cannot differ from its main client in transport, proxy or TLS; the
/// redirect policy, cookie jar and resolve override are the only parameters.
#[derive(Clone)]
struct TransportSpec {
    headers: HeaderMap,
    transport: TransportMode,
    proxy: Option<String>,
    /// Ignore the environment's proxy: connect straight to the destination.
    no_proxy: bool,
    /// One snapshot of the client's proxy routing (MIK-11415 PROXY.13).
    source: ProxySnapshot,
    /// The SSRF guard every client built from this spec carries, if any.
    guard: Option<SsrfGuard>,
}

impl TransportSpec {
    fn new(headers: HeaderMap, transport: TransportMode, source: ProxySnapshot) -> Self {
        Self {
            headers,
            transport,
            proxy: None,
            no_proxy: false,
            source,
            guard: None,
        }
    }

    fn guarded(mut self, guard: SsrfGuard) -> Self {
        self.guard = Some(guard);
        self
    }

    /// The redirect policy of a client that follows up to `max` hops.
    fn follow(&self, max: usize) -> reqwest::redirect::Policy {
        match &self.guard {
            Some(guard) => guard.redirect(max),
            None => reqwest::redirect::Policy::limited(max),
        }
    }

    fn via_proxy(mut self, proxy_url: &str) -> Self {
        self.proxy = Some(proxy_url.to_owned());
        self
    }

    /// `builder` routed as this spec says: through its proxy, or not through
    /// the environment's.
    fn proxied(&self, mut builder: reqwest::ClientBuilder) -> Result<reqwest::ClientBuilder> {
        if let Some(proxy_url) = &self.proxy {
            builder = builder.proxy(reqwest::Proxy::all(proxy_url)?);
        }
        if self.no_proxy {
            builder = builder.no_proxy();
        }
        Ok(builder)
    }

    fn build(
        &self,
        redirect_policy: reqwest::redirect::Policy,
        jar: Option<Arc<reqwest::cookie::Jar>>,
        hop: Option<Hop<'_>>,
    ) -> Result<Client> {
        self.build_as(HopTransport::Browser, redirect_policy, jar, hop)
    }

    /// [`Self::build`] on the transport `transport` names: the browser-like
    /// client, or the one that negotiates the HTTP version.
    fn build_as(
        &self,
        transport: HopTransport,
        redirect_policy: reqwest::redirect::Policy,
        jar: Option<Arc<reqwest::cookie::Jar>>,
        hop: Option<Hop<'_>>,
    ) -> Result<Client> {
        let base = match transport {
            HopTransport::Browser => accelerated_builder(&self.headers, self.transport),
            HopTransport::Negotiated => AcceleratedClient::negotiating_base(),
        };
        // A hop client takes its proxy from the snapshot in `route_hop`, which
        // starts by clearing any other; only the main client is routed here.
        let mut builder = if hop.is_some() {
            base
        } else {
            self.proxied(base)?
        };
        if let Some(jar) = jar {
            builder = builder.cookie_provider(Arc::new(crate::session::SuffixGuarded(jar)));
        }
        builder = match hop {
            Some(hop) => {
                let choice = hop_proxy(&self.source, hop.url);
                route_hop(
                    builder,
                    choice.as_ref(),
                    Some(&hop),
                    self.guard.as_ref().and_then(SsrfGuard::hop_resolver),
                )?
            }
            None => match &self.guard {
                Some(guard) => guard.apply(builder),
                None => builder,
            },
        };
        Ok(builder.redirect(redirect_policy).build()?)
    }

    /// The credential twin of a client built from this spec: the same
    /// transport, proxy and TLS, the main client's cookie jar, and no
    /// redirects. It carries the spec's own guard as a credential guard, so
    /// every hop of a login is approved as a request on this client is.
    fn secret_twin(&self, jar: &Arc<reqwest::cookie::Jar>) -> SecretTwin {
        let spec = self.clone();
        let jar = Arc::clone(jar);
        SecretTwin::Built(SecretPost {
            build: Arc::new(move |url: &Url, pin: Option<SocketAddr>| {
                spec.build(
                    reqwest::redirect::Policy::none(),
                    Some(Arc::clone(&jar)),
                    Some(Hop { url, pin }),
                )
            }),
            guard: self.guard.as_ref().map(HopGuard::from_guard),
        })
    }
}

fn accelerated_builder(
    headers: &reqwest::header::HeaderMap,
    transport: TransportMode,
) -> reqwest::ClientBuilder {
    let alpn = match transport {
        TransportMode::Http2Adaptive => crate::tls::Alpn::Http1And2,
        TransportMode::Http1Only => crate::tls::Alpn::Http1,
    };
    let mut builder = crate::tls::reqwest_builder(alpn)
        .pool_max_idle_per_host(10)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_mins(1))
        .tcp_nodelay(true)
        .brotli(true)
        .zstd(true)
        .gzip(true)
        .deflate(true)
        .default_headers(headers.clone())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .cookie_store(true);

    builder = match transport {
        TransportMode::Http2Adaptive => builder.http2_adaptive_window(true),
        TransportMode::Http1Only => builder.http1_only(),
    };

    builder
}

/// An empty cookie jar this type can reach, so cookies given up front
/// (`nab login --cookies`) join the jar instead of a fixed header.
fn new_jar() -> Arc<reqwest::cookie::Jar> {
    Arc::new(reqwest::cookie::Jar::default())
}

/// The jars of one redirect chain by scheme, host (empty when the split is by
/// scheme and port only) and effective port.
type JarsBySchemeAndPort = HashMap<(String, String, Option<u16>), Arc<reqwest::cookie::Jar>>;

/// The cookie jars of one redirect chain, one per scheme and effective port:
/// reqwest's cookie rules look at domain, path and `Secure`, never at the
/// port, so one jar for the whole chain would hand a cookie set by `host:8443`
/// to another service on `host:9000`. A [`CookieCarry`] splits by full origin
/// as well, so a cookie with a shared `Domain` set by one host never reaches a
/// sibling host.
struct ChainJars {
    jars: std::sync::Mutex<JarsBySchemeAndPort>,
    by_origin: bool,
}

impl ChainJars {
    fn new() -> Self {
        Self {
            jars: std::sync::Mutex::new(HashMap::new()),
            by_origin: false,
        }
    }

    /// Jars split by scheme, host and port.
    fn by_origin() -> Self {
        Self {
            by_origin: true,
            ..Self::new()
        }
    }

    /// The jar for `url`'s scheme and port (a default port counts as itself),
    /// and its host when the split is by origin.
    fn jar_for(&self, url: &Url) -> Arc<reqwest::cookie::Jar> {
        let host = if self.by_origin {
            url.host_str().unwrap_or_default().to_owned()
        } else {
            String::new()
        };
        let key = (url.scheme().to_owned(), host, url.port_or_known_default());
        let mut jars = self
            .jars
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(jars.entry(key).or_insert_with(new_jar))
    }
}

/// What two redirect chains share when they are two requests of one visit, such
/// as the form page and the submit of `nab submit`: the cookie jars, the names
/// the server has set or cleared, and the browser's cookies with the origin
/// they belong to. Make one with [`Default`] and pass it to
/// [`AcceleratedClient::request_safe_with_cookie_carry`] for each request.
#[doc(hidden)]
#[derive(Default)]
pub struct CookieCarry {
    state: std::sync::Mutex<CarryState>,
}

impl std::fmt::Debug for CookieCarry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CookieCarry").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct CarryState {
    /// Created by the first chain.
    jars: Option<Arc<ChainJars>>,
    /// Every name a response of an earlier chain set or cleared.
    touched: std::collections::HashSet<String>,
    /// The browser cookies still allowed: dropped for good at the first hop
    /// that is not on `rows_origin`, in any chain.
    rows: Option<crate::auth::cookies::BrowserRows>,
    rows_origin: Option<url::Origin>,
    /// Whether the first chain has read the browser's cookies.
    started: bool,
}

impl CookieCarry {
    fn state(&self) -> std::sync::MutexGuard<'_, CarryState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The `Cookie` header of one hop: the caller's own cookies of names the jar
/// does not hold, then the jar's cookies in their order. A server's update of
/// a cookie replaces every caller value of that name; two jar cookies of one
/// name (set for different paths) both stay. `None` when there is nothing to
/// send.
fn compose_cookie_header(caller: Option<&str>, jar: Option<&str>) -> Option<String> {
    let pairs = |header: Option<&str>| -> Vec<String> {
        header
            .into_iter()
            .flat_map(|header| header.split(';'))
            .map(str::trim)
            .filter(|pair| !pair.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let name = |pair: &str| {
        pair.split_once('=')
            .map_or(pair, |(name, _)| name)
            .to_owned()
    };
    let from_jar = pairs(jar);
    let jar_names: Vec<String> = from_jar.iter().map(|pair| name(pair)).collect();
    let mut merged: Vec<String> = pairs(caller)
        .into_iter()
        .filter(|pair| !jar_names.contains(&name(pair)))
        .collect();
    merged.extend(from_jar);
    (!merged.is_empty()).then(|| merged.join("; "))
}

/// The names of the cookies a response sets or clears: every `Set-Cookie`
/// field with a readable name, whether the jar accepts it or not. The name is
/// read from the field's bytes, so non-ASCII bytes after it do not hide it.
fn set_cookie_names(headers: &HeaderMap) -> impl Iterator<Item = String> + '_ {
    headers
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| {
            let first = value.as_bytes().split(|byte| *byte == b';').next()?;
            let name = first.split(|byte| *byte == b'=').next()?;
            let name = std::str::from_utf8(name).ok()?.trim();
            (!name.is_empty() && first.contains(&b'=')).then(|| name.to_owned())
        })
}

impl AcceleratedClient {
    fn from_parts(
        client: Client,
        no_redirect_client: Client,
        profile: BrowserProfile,
        safe_client_config: Option<TransportSpec>,
        guard: Option<SsrfGuard>,
        cookies: Option<Arc<dyn reqwest::cookie::CookieStore>>,
        secret_twin: SecretTwin,
    ) -> Self {
        Self {
            client,
            no_redirect_client,
            profile: Arc::new(RwLock::new(profile)),
            safe_client_config,
            guard,
            cookies,
            own_jar: None,
            secret_twin,
            callers_hop_client: false,
            follows_redirects: true,
            #[cfg(test)]
            fixture_hops: None,
        }
    }

    /// This client with the concrete jar behind its cookie store recorded.
    fn with_own_jar(mut self, jar: Arc<reqwest::cookie::Jar>) -> Self {
        self.own_jar = Some(jar);
        self
    }

    /// Test support: every hop of a credential continuation is approved as a
    /// loopback fixture's is (`localhost` and 127.0.0.0/8 only, http or
    /// https); any other destination goes to the SSRF policy.
    #[cfg(test)]
    pub(crate) fn admitting_fixture_hops(mut self) -> Self {
        self.fixture_hops = Some(Arc::new(|url: &Url, _: Option<&PreLookup>| {
            loopback_redirect_allowed_for_tests(url)
        }));
        self
    }

    /// This client with its follow-no-redirect choice recorded.
    fn without_redirects(mut self) -> Self {
        self.follows_redirects = false;
        self
    }

    /// Whether the client follows redirects; `false` when it was built to
    /// follow none.
    ///
    /// For a client nab did not build ([`Self::from_clients`]; a
    /// [`Self::from_client`] client has no checked requests) this is only the
    /// default the checked helpers use for their redirect limit: nab cannot
    /// read the supplied clients' own redirect policy, and that policy governs
    /// only their own raw requests. A checked request follows redirects in
    /// nab's own loop, up to [`SafeFetchConfig::max_redirects`]; set it to 0 to
    /// follow none.
    pub(crate) fn follows_redirects(&self) -> bool {
        self.follows_redirects
    }

    /// A client for a named session: its client, fingerprint and cookie
    /// store, so cookies supplied to a login join the session's store.
    ///
    /// # Errors
    ///
    /// Fails when the redirect-checking client cannot be built.
    #[doc(hidden)]
    pub fn from_session(entry: &crate::session::SessionEntry) -> Result<Self> {
        Self::from_session_with_policy(entry, SsrfPolicy::from_env())
    }

    /// [`Self::from_session`] for a caller that holds the policy its ordinary
    /// requests on the session run under: every hop of a login is judged by
    /// that very policy, on the route the session's own client takes (the
    /// environment's proxies), as any request on it is.
    ///
    /// # Errors
    ///
    /// Fails when the redirect-checking client cannot be built.
    pub(crate) fn from_session_with_policy(
        entry: &crate::session::SessionEntry,
        policy: SsrfPolicy,
    ) -> Result<Self> {
        let guard = SsrfGuard::new(policy, &Route::Environment);
        Self::from_session_guarded(entry, guard, None)
    }

    /// Test support: a named session's client whose credential approval also
    /// accepts `allowed`, the test server's own address, so a login test can
    /// use the session's real cookie path against loopback. Every other
    /// destination is approved by the SSRF policy as in [`Self::from_session`].
    #[cfg(test)]
    pub(crate) fn from_test_session(
        entry: &crate::session::SessionEntry,
        allowed: SocketAddr,
    ) -> Result<Self> {
        let policy = SsrfPolicy::from_env();
        let guard = SsrfGuard::new(policy.clone(), &Route::Environment);
        let approval = admitting_socket(
            allowed,
            Arc::new(move |url: &Url, lookup: Option<&PreLookup>| {
                session_approval(url, &policy, lookup)
            }),
        );
        Self::from_session_guarded(entry, guard, Some(approval))
    }

    /// Test support: a named session's client whose guard exempts the proxy
    /// host `names` (deny-all policy), as the environment's proxy hosts are.
    #[cfg(test)]
    pub(crate) fn from_test_session_exempting(
        entry: &crate::session::SessionEntry,
        names: &[&str],
    ) -> Result<Self> {
        Self::from_session_guarded(entry, SsrfGuard::exempting_for_test(names), None)
    }

    /// Test support: a named session's client whose credential approval uses
    /// the deny-all SSRF policy whatever the runner's environment says.
    #[cfg(test)]
    pub(crate) fn from_test_session_denying_private(
        entry: &crate::session::SessionEntry,
    ) -> Result<Self> {
        Self::from_session_with_policy(entry, SsrfPolicy::deny_all())
    }

    /// A named session's client, checking under `guard`. `approval` replaces
    /// the guard's own approval of credential destinations (a test seam).
    fn from_session_guarded(
        entry: &crate::session::SessionEntry,
        guard: SsrfGuard,
        approval: Option<HopApprover>,
    ) -> Result<Self> {
        let profile = entry.profile().clone();
        let jar = entry.jar().clone();
        let mut hop = HopGuard::from_guard(&guard);
        hop.approve_override = approval;
        let twin = SecretTwin::Built(SecretPost {
            build: {
                let (profile, jar) = (profile.clone(), jar.clone());
                // The same matcher the guard classifies the route with, and
                // the guard's resolver, both fixed when the guard was built.
                let source = guard.names.environment_matcher();
                let resolver = guard
                    .names
                    .resolver_applies()
                    .then(|| Arc::clone(&guard.resolver));
                Arc::new(move |url: &Url, pin: Option<SocketAddr>| {
                    let builder = crate::session::session_client_builder(&profile, jar.clone());
                    let choice = hop_proxy(&source, url);
                    let builder = route_hop(
                        builder,
                        choice.as_ref(),
                        Some(&Hop { url, pin }),
                        resolver.as_deref(),
                    )?;
                    Ok(builder.build()?)
                })
            },
            guard: Some(hop),
        });
        Self::from_client_with_profile(
            entry.client().clone(),
            profile,
            Some(jar),
            twin,
            Some(guard),
        )
    }

    /// Fails for a client made by [`Self::from_client`]: it holds one
    /// supplied `reqwest::Client` whose route (a proxy, a resolver) nab cannot
    /// read, and a checked request would go out on a separate client of nab's
    /// own that does not use that route. A client made by
    /// [`Self::from_clients`] (the caller supplies the hop client), by nab, or
    /// for a named session is not affected. Derived from fields every client
    /// already has: an opaque twin, no transport record, no caller-supplied
    /// hop client.
    ///
    /// Called first on the checked path, so a refused request makes no name
    /// lookup, no validation and no gate admission.
    fn ensure_route_is_known(&self) -> Result<()> {
        if matches!(self.secret_twin, SecretTwin::Opaque)
            && self.safe_client_config.is_none()
            && !self.callers_hop_client
        {
            return Err(anyhow::Error::new(RouteUnknown));
        }
        Ok(())
    }

    /// Fails unless this client may carry a password or OTP: one nab built
    /// itself, or a named session's. A client made from reqwest clients the
    /// caller supplied is refused here, before anything is sent, because nab
    /// cannot tell where its requests go, what cookies it keeps or how it
    /// follows redirects.
    pub(crate) fn ensure_can_submit_credentials(&self) -> Result<()> {
        self.secret_post_client().map(|_| ())
    }

    /// What the credential POST loop sends through: a redirect-free client
    /// on this client's own network path, cookie store and TLS.
    ///
    /// # Errors
    ///
    /// Fails, before anything is sent, for a client made from reqwest clients
    /// the caller supplied.
    pub(crate) fn secret_post_client(&self) -> Result<&SecretPost> {
        match &self.secret_twin {
            SecretTwin::Built(post) => Ok(post),
            SecretTwin::Opaque => anyhow::bail!(
                "This client cannot submit credentials: it was made from reqwest clients \
                 supplied by the caller. Build it with AcceleratedClient::new() (or another \
                 nab constructor), or with AcceleratedClient::from_session for a named session"
            ),
        }
    }

    /// The `Cookie` header value this client's cookie store would send to
    /// `url` right now, if any. A caller that must know what a request
    /// carried reads it once and sends that value itself, so the store is not
    /// read a second time at send time (a cookie may expire in between).
    pub(crate) fn cookie_header_for(&self, url: &Url) -> Option<reqwest::header::HeaderValue> {
        self.cookies.as_ref().and_then(|store| store.cookies(url))
    }

    /// Add the pairs of a `Cookie:` header value to this client's cookie
    /// store for `url` (see [`crate::session::import_cookie_header`] for the
    /// rule). Returns false, adding nothing, when the store is not reachable.
    pub(crate) fn add_cookies(&self, cookie_header: &str, url: &Url) -> bool {
        let Some(store) = &self.cookies else {
            return false;
        };
        crate::session::import_cookie_header(store.as_ref(), cookie_header, url);
        true
    }

    /// Create a new accelerated HTTP client.
    ///
    /// This client has no SSRF guard: it refuses no destination, not even the
    /// host name of the proxy the environment sends it through, and pins no
    /// address. Use [`Self::new_guarded`] for a URL you do not trust.
    ///
    /// It decides whether a *checked request* looks a destination name up on
    /// this machine by the proxy settings of the environment it was built
    /// from, as the guarded constructors do: a name an `HTTP_PROXY`,
    /// `HTTPS_PROXY` or `ALL_PROXY` carries (`NO_PROXY` and the URL's scheme
    /// decide that) is left to that proxy, which must enforce the address
    /// policy itself; a name no proxy carries, or one a `socks4://` or
    /// `socks5://` proxy leaves to the client, is looked up here and a private
    /// answer is refused. Requests sent on [`Self::inner`] are never checked.
    pub fn new() -> Result<Self> {
        Self::with_profile(random_profile())
    }

    /// Create client with specific browser profile
    pub fn with_profile(profile: BrowserProfile) -> Result<Self> {
        // Both clients offer h2 and http/1.1 via ALPN so HTTP/1.1-only servers
        // (e.g. the Hacker News Firebase API) negotiate instead of failing TLS.
        Self::with_spec(profile, TransportMode::Http2Adaptive)
    }

    /// Create a client that forces HTTP/1.1 for origin servers with HTTP/2 issues.
    pub fn new_http1_only() -> Result<Self> {
        Self::with_spec(random_profile(), TransportMode::Http1Only)
    }

    /// A client that checks, under `policy`, the connections and redirect hops
    /// it can see against disallowed addresses (MIK-11358). Use it for any URL
    /// that untrusted input can influence; [`Self::new`] does no such check.
    /// How much it sees depends on the route: on [`Route::Direct`] every
    /// connection; behind a proxy, less (see [`Route`]).
    ///
    /// On [`Route::Direct`] every connection resolves its name through the
    /// policy, so the address checked is the one connected to; an IP-literal
    /// host and each redirect hop's scheme are checked too. Behind a proxy,
    /// where names are resolved depends on the route and the proxy's scheme:
    /// see [`Route`] for what is checked then.
    ///
    /// A proxy you configured is trusted to vet the addresses it connects to;
    /// see [`Route`] for what nab checks at each stage (through a proxy that
    /// resolves names itself, the first URL and every redirect hop get the
    /// scheme and IP-literal checks only). If you serve untrusted
    /// URLs behind an internal proxy, filter at the proxy, to the same
    /// destination policy: no private, loopback or link-local addresses. For
    /// requests built from untrusted URLs, use `request_safe`, which checks
    /// every hop.
    ///
    /// [`Self::check_url`] checks the first URL, for a clear early error.
    pub fn new_guarded(policy: SsrfPolicy, redirects: Redirects, route: &Route) -> Result<Self> {
        Self::with_guard(
            SsrfGuard::new(policy, route),
            redirects,
            route,
            TransportMode::Http2Adaptive,
            None,
        )
    }

    /// [`Self::new_guarded`] for a client that is not a browser: it says
    /// `user_agent` on every request and every redirect hop.
    pub(crate) fn new_guarded_as(
        policy: SsrfPolicy,
        redirects: Redirects,
        route: &Route,
        user_agent: &'static str,
    ) -> Result<Self> {
        Self::with_guard(
            SsrfGuard::new(policy, route),
            redirects,
            route,
            TransportMode::Http2Adaptive,
            Some(user_agent),
        )
    }

    /// [`Self::new_guarded`] forcing HTTP/1.1, as [`Self::new_http1_only`]
    /// does for [`Self::new`].
    pub fn new_guarded_http1_only(
        policy: SsrfPolicy,
        redirects: Redirects,
        route: &Route,
    ) -> Result<Self> {
        Self::with_guard(
            SsrfGuard::new(policy, route),
            redirects,
            route,
            TransportMode::Http1Only,
            None,
        )
    }

    /// Check `url`, the first URL a request is about to be sent to, by the
    /// rule of [`Route`] for this client's route: a name is looked up on this
    /// machine only where the client resolves it (a blocking lookup, so not
    /// for a runtime thread), and the name of a configured proxy is refused.
    /// Always passes on a client built without a guard.
    ///
    /// # Errors
    ///
    /// Fails with the SSRF refusal `nab fetch` gives for the same URL.
    pub fn check_url(&self, url: &str) -> Result<()> {
        let Some(guard) = self.guard.as_ref() else {
            return Ok(());
        };
        let url: Url = url
            .parse()
            .map_err(|e| anyhow::anyhow!("Invalid URL: {e}"))?;
        guard.check_hop(&url)?;
        Ok(())
    }

    /// Test support: a guarded client (deny-all policy, follows redirects)
    /// whose resolver exempts the proxy host names in `names`.
    #[cfg(test)]
    pub(crate) fn new_guarded_exempting_for_test(names: &[&str]) -> Result<Self> {
        Self::with_guard(
            SsrfGuard::exempting_for_test(names),
            Redirects::Follow,
            &Route::Direct,
            TransportMode::Http2Adaptive,
            None,
        )
    }

    /// Refuses `url` when its host is the name of a proxy this client's guard
    /// exempts from the address policy. No lookup is made, so it is safe on a
    /// runtime thread; it is for code that sends on [`Self::inner`] without
    /// [`Self::check_url`]. A client built without a guard never refuses.
    ///
    /// # Errors
    ///
    /// Fails with the SSRF refusal when the host is a configured proxy's name.
    pub(crate) fn refuse_proxy_name(&self, url: &str) -> Result<()> {
        if let Some(guard) = self.guard.as_ref() {
            let parsed = Url::parse(url).map_err(|e| anyhow::anyhow!("Invalid URL: {e}"))?;
            guard.refuse_proxy_name(&parsed)?;
        }
        Ok(())
    }

    /// Test support: [`Self::new_guarded`] with the DNS lookup replaced by
    /// `lookup`, and the answers in `admit` exempt from the policy (a
    /// fixture's own socket).
    #[cfg(test)]
    pub(crate) fn new_guarded_for_test(
        policy: SsrfPolicy,
        redirects: Redirects,
        lookup: GuardLookup,
        admit: Vec<SocketAddr>,
    ) -> Result<Self> {
        let mut guard = SsrfGuard::new(policy.clone(), &Route::Direct);
        guard.resolver = Arc::new(SsrfResolver {
            policy,
            exempt: Vec::new(),
            lookup: Some(lookup),
            admit,
        });
        Self::with_guard(
            guard,
            redirects,
            &Route::Direct,
            TransportMode::Http2Adaptive,
            None,
        )
    }

    /// Test support: the guarded Tor client ([`Route::Tor`]'s guard and
    /// transport) with the SOCKS endpoint `socks_url` in place of
    /// [`TOR_PROXY_URL`], so a fixture on an ephemeral port can stand in for Tor.
    #[cfg(test)]
    pub(crate) fn new_guarded_tor_at(
        policy: SsrfPolicy,
        redirects: Redirects,
        socks_url: &str,
    ) -> Result<Self> {
        Self::with_guard(
            SsrfGuard::new(policy, &Route::Tor),
            redirects,
            &Route::Proxy(socks_url.to_owned()),
            TransportMode::Http2Adaptive,
            None,
        )
    }

    /// `user_agent`, when given, is the client's own User-Agent in place of a
    /// browser profile's, so it stays on every redirect hop (a hop that
    /// leaves the origin sends none of the caller's request headers).
    fn with_guard(
        guard: SsrfGuard,
        redirects: Redirects,
        route: &Route,
        transport: TransportMode,
        user_agent: Option<&'static str>,
    ) -> Result<Self> {
        let profile = random_profile();
        let mut headers = profile.to_headers();
        if let Some(user_agent) = user_agent {
            headers.insert(
                reqwest::header::USER_AGENT,
                reqwest::header::HeaderValue::from_static(user_agent),
            );
        }
        let source = match route {
            Route::Direct => None,
            Route::Environment => guard.names.environment_matcher(),
            Route::Proxy(url) => explicit_snapshot(url)?,
            Route::Tor => explicit_snapshot(TOR_PROXY_URL)?,
        };
        let mut spec = TransportSpec::new(headers, transport, source).guarded(guard.clone());
        match route {
            // Straight to the destination, whatever the environment says.
            Route::Direct => spec.no_proxy = true,
            Route::Environment => {}
            Route::Proxy(url) => spec = spec.via_proxy(url),
            Route::Tor => spec = spec.via_proxy(TOR_PROXY_URL),
        }
        let jar = new_jar();
        let main_policy = match redirects {
            Redirects::Follow => spec.follow(10),
            Redirects::NoFollow => reqwest::redirect::Policy::none(),
        };
        let client = spec.build(main_policy, Some(Arc::clone(&jar)), None)?;
        let no_redirect_client = match redirects {
            Redirects::Follow => spec.build(reqwest::redirect::Policy::none(), None, None)?,
            Redirects::NoFollow => client.clone(),
        };
        let secret_twin = spec.secret_twin(&jar);
        let built = Self::from_parts(
            client,
            no_redirect_client,
            profile,
            Some(spec),
            Some(guard),
            Some(Arc::clone(&jar) as Arc<dyn reqwest::cookie::CookieStore>),
            secret_twin,
        )
        .with_own_jar(jar);
        Ok(match redirects {
            Redirects::Follow => built,
            Redirects::NoFollow => built.without_redirects(),
        })
    }

    /// A client whose main client and redirect-checking twin share one
    /// transport.
    fn with_spec(profile: BrowserProfile, transport: TransportMode) -> Result<Self> {
        let spec = TransportSpec::new(profile.to_headers(), transport, environment_snapshot());

        let jar = new_jar();
        let client = spec.build(spec.follow(10), Some(Arc::clone(&jar)), None)?;
        let no_redirect_client = spec.build(reqwest::redirect::Policy::none(), None, None)?;

        let secret_twin = spec.secret_twin(&jar);
        Ok(Self::from_parts(
            client,
            no_redirect_client,
            profile,
            Some(spec),
            None,
            Some(Arc::clone(&jar) as Arc<dyn reqwest::cookie::CookieStore>),
            secret_twin,
        )
        .with_own_jar(jar))
    }

    /// Create client from an existing `reqwest::Client` (for raw requests with
    /// custom configuration: timeouts, certificates, a proxy)
    ///
    /// The supplied client carries this client's raw requests (`fetch`,
    /// `inner`) on its own route, proxy included, with its own timeouts and
    /// certificates.
    ///
    /// A checked request ([`Self::request_safe`], [`Self::fetch_safe`]) is
    /// refused on a client made this way, with an error that names
    /// [`Self::from_clients`], before any name lookup: nab cannot read the
    /// supplied client's route, and a checked request would go out on a
    /// separate client of nab's own that does not use it. To check requests
    /// on a proxy route, build the client with [`Self::from_clients`] and a
    /// redirect-free hop client on that proxy.
    ///
    /// A client made this way cannot submit credentials (see
    /// [`crate::login`]): nab does not know the network path, cookie store or
    /// redirect policy of the `reqwest::Client` it is given. Use
    /// [`Self::new`] or another nab constructor for a login.
    ///
    /// The supplied client's own redirect policy is not read and governs its
    /// raw requests.
    pub fn from_client(client: Client) -> Result<Self> {
        Self::from_client_with_profile(client, random_profile(), None, SecretTwin::Opaque, None)
    }

    /// Create client from existing normal and no-redirect `reqwest::Client`s.
    ///
    /// Use this when transport configuration such as a proxy must apply to both
    /// the ordinary client and the manually validated redirect client.
    ///
    /// A client made this way cannot submit credentials: see [`Self::from_client`].
    ///
    /// [`Self::request_safe`] validates every URL it sends on such a client but
    /// cannot pin the connection to the approved address: nab does not own the
    /// supplied clients' resolver.
    ///
    /// A redirect that leaves the origin is not followed on such a client: the
    /// answer is the redirect response itself. The supplied no-redirect client
    /// may carry default headers nab cannot see or remove (see
    /// [`Self::from_clients_with_profile`]). A redirect inside one origin is
    /// followed by nab's loop, up to `max_redirects`. The first client's
    /// redirect policy governs only its own raw requests; the second client
    /// must have redirects disabled (`redirect::Policy::none()`), because nab
    /// validates each hop before it sends it and a hop client that followed a
    /// redirect itself would skip that check.
    ///
    /// nab keeps no cookie jar for such a client. A cookie one read sets
    /// reaches the next read (a site rule's primary read and its fallback read
    /// included) only through a cookie store of the supplied clients' own.
    pub fn from_clients(client: Client, no_redirect_client: Client) -> Result<Self> {
        Self::from_clients_with_profile(client, no_redirect_client, random_profile())
    }

    /// Create client from existing normal and no-redirect clients with a fixed profile.
    ///
    /// A client made this way cannot submit credentials: see [`Self::from_client`].
    ///
    /// A redirect that leaves the origin is not followed on such a client:
    /// the answer is the redirect response itself. The supplied no-redirect
    /// client may carry default headers nab cannot see or remove, and nab
    /// cannot send a hop without them.
    pub fn from_clients_with_profile(
        client: Client,
        no_redirect_client: Client,
        profile: BrowserProfile,
    ) -> Result<Self> {
        let mut built = Self::from_parts(
            client,
            no_redirect_client,
            profile,
            None,
            None,
            None,
            SecretTwin::Opaque,
        );
        built.callers_hop_client = true;
        Ok(built)
    }

    /// Create a client that routes all traffic through the Tor SOCKS5 proxy.
    ///
    /// Uses `socks5h://127.0.0.1:9050` (the `h` suffix means DNS resolution
    /// happens through the proxy, preventing DNS leaks to the local resolver).
    /// The client is the guarded Tor client ([`Route::Tor`]): it resolves no
    /// name on this machine on any path, including the checked request path,
    /// and checks only the scheme and an IP-literal host of a URL. Plain
    /// `fetch` checks redirect targets that way, not the first URL; use
    /// [`Self::request_safe`] to check the first URL too.
    ///
    /// Returns an error if the SOCKS5 proxy URL cannot be parsed.  A connection
    /// refused at fetch time is handled by the caller.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use nab::AcceleratedClient;
    ///
    /// #[tokio::main]
    /// async fn main() -> anyhow::Result<()> {
    ///     let client = AcceleratedClient::with_tor_proxy()?;
    ///     let html = client.fetch_text("https://check.torproject.org").await?;
    ///     println!("{html}");
    ///     Ok(())
    /// }
    /// ```
    pub fn with_tor_proxy() -> Result<Self> {
        // The guarded Tor client: its guard records the route, so the checked
        // request path resolves no name on this machine (MIK-11484). It also
        // refuses a private IP-literal redirect target.
        Self::new_guarded(SsrfPolicy::deny_all(), Redirects::Follow, &Route::Tor)
    }

    /// A client through the SOCKS proxy at `proxy_url`, with no SSRF guard.
    #[cfg(test)]
    fn with_socks_proxy_url(proxy_url: &str) -> Result<Self> {
        let profile = random_profile();
        let spec = TransportSpec::new(
            profile.to_headers(),
            TransportMode::Http2Adaptive,
            explicit_snapshot(proxy_url)?,
        )
        .via_proxy(proxy_url);
        let jar = new_jar();
        let inner = spec.build(
            reqwest::redirect::Policy::limited(10),
            Some(Arc::clone(&jar)),
            None,
        )?;
        let no_redirect_client = spec.build(reqwest::redirect::Policy::none(), None, None)?;
        let secret_twin = spec.secret_twin(&jar);
        Ok(Self::from_parts(
            inner,
            no_redirect_client,
            profile,
            None,
            None,
            Some(jar),
            secret_twin,
        ))
    }

    /// A client around `client`, with a redirect-checking twin built for
    /// `profile`; `cookies` is `client`'s cookie store when the caller has it.
    /// `guard` is the guard of a client that checks (a named session's), or
    /// `None` for one that does not.
    fn from_client_with_profile(
        client: Client,
        profile: BrowserProfile,
        cookies: Option<Arc<dyn reqwest::cookie::CookieStore>>,
        secret_twin: SecretTwin,
        guard: Option<SsrfGuard>,
    ) -> Result<Self> {
        let no_redirect_client = TransportSpec::new(
            profile.to_headers(),
            TransportMode::Http2Adaptive,
            environment_snapshot(),
        )
        .build(reqwest::redirect::Policy::none(), None, None)?;

        Ok(Self::from_parts(
            client,
            no_redirect_client,
            profile,
            None,
            guard,
            cookies,
            secret_twin,
        ))
    }

    /// Test support: a client nab built from `make`, so it may carry
    /// credentials, for a test that must trust its own CA. It keeps a cookie
    /// jar, shared with its credential twin, as a nab-built client does.
    #[cfg(test)]
    pub(crate) fn from_test_builder(
        make: impl Fn() -> reqwest::ClientBuilder + Send + Sync + 'static,
    ) -> Result<Self> {
        let make = Arc::new(make);
        let jar = Arc::new(reqwest::cookie::Jar::default());
        let client = make().cookie_provider(Arc::clone(&jar)).build()?;
        let build: TwinFactory = {
            let make = Arc::clone(&make);
            let jar = Arc::clone(&jar);
            Arc::new(move |url: &Url, pinned: Option<SocketAddr>| {
                let base = make().cookie_provider(Arc::clone(&jar));
                let base = base.redirect(reqwest::redirect::Policy::none());
                let routed = match (pinned, url.host_str()) {
                    (Some(addr), Some(host)) => base.resolve(host, addr),
                    _ => base,
                };
                Ok(routed.build()?)
            })
        };
        let twin = SecretTwin::Built(SecretPost { build, guard: None });
        let store: Arc<dyn reqwest::cookie::CookieStore> = jar;
        Self::from_client_with_profile(client, random_profile(), Some(store), twin, None)
    }

    /// Create client that doesn't follow redirects (for auth flows)
    pub fn new_no_redirect() -> Result<Self> {
        let profile = random_profile();
        let spec = TransportSpec::new(
            profile.to_headers(),
            TransportMode::Http2Adaptive,
            environment_snapshot(),
        );

        let jar = new_jar();
        let client = spec.build(
            reqwest::redirect::Policy::none(),
            Some(Arc::clone(&jar)),
            None,
        )?;

        let no_redirect_client = client.clone();

        let secret_twin = spec.secret_twin(&jar);
        Ok(Self::from_parts(
            client,
            no_redirect_client,
            profile,
            Some(spec),
            None,
            Some(Arc::clone(&jar) as Arc<dyn reqwest::cookie::CookieStore>),
            secret_twin,
        )
        .with_own_jar(jar)
        .without_redirects())
    }

    /// Fetch a URL with all accelerations.
    ///
    /// The first URL is not checked or pinned here. On a guarded client over a
    /// `socks4://` or `socks5://` proxy, nothing vets or pins its destination
    /// either; use `request_safe` for a URL you do not trust (see [`Route`]).
    #[instrument(skip(self), fields(url = %loggable_url(url)))]
    pub async fn fetch(&self, url: &str) -> Result<Response> {
        debug!("Fetching with acceleration");
        let response = self.client.get(url).send().await?;

        // The header's value is the server's text: log that it is there only.
        info!(
            status = %response.status(),
            version = ?response.version(),
            has_content_encoding = response.headers().contains_key("content-encoding"),
            "Response received"
        );

        Ok(response)
    }

    /// Fetch and return body as string, refusing a body over the size cap.
    ///
    /// Like [`Self::fetch`], it neither checks nor pins its first URL: use
    /// `request_safe` for a URL you do not trust.
    pub async fn fetch_text(&self, url: &str) -> Result<String> {
        let response = self.fetch(url).await?;
        read_text_capped(response).await
    }

    /// Get current browser profile
    pub async fn profile(&self) -> BrowserProfile {
        self.profile.read().await.clone()
    }

    /// The builder the negotiating credential client starts from: ALPN,
    /// compression, timeouts and the routing of the client's own transport.
    /// (Rule reads send their hops on [`Self::negotiating_base`] through the
    /// checked loop.)
    fn negotiating_builder(spec: &TransportSpec) -> Result<reqwest::ClientBuilder> {
        spec.proxied(Self::negotiating_base())
    }

    /// The negotiating client before any routing: ALPN, compression, timeouts.
    fn negotiating_base() -> reqwest::ClientBuilder {
        crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .gzip(true)
            .brotli(true)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
    }

    /// Rotate to a new random browser profile.
    ///
    /// Reqwest bakes default headers into the client at construction time, so this
    /// client cannot swap profiles in place without rebuilding the underlying
    /// connection pools. Callers that need a different fingerprint should create a
    /// new `AcceleratedClient` with the desired profile instead.
    pub async fn rotate_profile(&self) -> Result<()> {
        // Preserve the async API for existing callers even though rotation is now
        // rejected explicitly for truthfulness.
        drop(self.profile.read().await);
        bail!(
            "Cannot rotate browser profile on an existing client; create a new AcceleratedClient with the desired profile"
        )
    }

    /// Fetch with SSRF protection, DNS pinning, redirect validation, and body size cap.
    ///
    /// This is the recommended method for fetching untrusted URLs. It:
    /// 1. Validates the URL host against the SSRF deny list
    /// 2. Pins the DNS resolution to prevent rebinding attacks
    ///    (where this machine looks the name up: a direct connection, or a
    ///    name a `socks4://` or `socks5://` proxy leaves to the client; a
    ///    proxy that resolves names itself, or Tor, gets the scheme and
    ///    IP-literal check only, and the proxy must enforce the address
    ///    policy: see [`Route`]; a client built with [`Self::new`] decides the
    ///    same way by the environment's proxy settings, and a client made from
    ///    the caller's own clients looks the name up on every route)
    /// 3. Follows redirects manually, validating each hop
    /// 4. Caps the response body size to prevent OOM
    /// 5. Sends `Accept: text/markdown` for Cloudflare Markdown for Agents support
    #[instrument(skip(self, config), fields(url = %loggable_url(url)))]
    pub async fn fetch_safe(
        &self,
        url: &str,
        config: &SafeFetchConfig,
    ) -> Result<SafeFetchResponse> {
        self.request_safe(
            url,
            SafeRequestOptions {
                config: config.clone(),
                ..SafeRequestOptions::default()
            },
        )
        .await
    }

    /// Send a request with SSRF protection, redirect validation, and a body cap.
    ///
    /// Unlike [`Self::fetch_safe`], this supports non-GET methods, additional
    /// headers, and request bodies while preserving the same safety guarantees.
    ///
    /// The SSRF policy in [`SafeRequestOptions::ssrf_policy`] governs both the
    /// initial URL and every redirect hop. It defaults to
    /// [`SsrfPolicy::deny_all`]; callers that opt in to private addresses
    /// (issue #107) supply a relaxed policy here.
    ///
    /// Each hop connects to the address its check approved, except on a client
    /// made by [`Self::from_clients`] (the hop client is the caller's: the URL
    /// is checked, the connection is not pinned) and for a request a proxy
    /// carries (the proxy resolves the host itself).
    ///
    /// # Errors
    ///
    /// A client made by [`Self::from_client`] is refused first, before any name
    /// lookup, with an error that names [`Self::from_clients`]: nab cannot read
    /// the route of the client it was given.
    #[instrument(skip(self, options), fields(url = %loggable_url(url), method = %options.method))]
    pub async fn request_safe(
        &self,
        url: &str,
        options: SafeRequestOptions,
    ) -> Result<SafeFetchResponse> {
        self.request_safe_with_gate(url, options, &NoGate, ReadBody::Always)
            .await
    }

    /// [`Self::request_safe`] with a gate on every hop and a say in whether the
    /// final body is read, validated under `options.ssrf_policy` all the same.
    ///
    /// A plain function returning the future, not an `async fn` that awaits
    /// it: a second async layer would hold the options a second time in every
    /// caller's future (clippy `large_futures`).
    pub(crate) fn request_safe_with_gate<'a>(
        &'a self,
        url: &'a str,
        options: SafeRequestOptions,
        gate: &'a dyn HopGate,
        read_body: ReadBody,
    ) -> impl std::future::Future<Output = Result<SafeFetchResponse>> + 'a {
        self.request_safe_with_rows(url, options, gate, Sending::browser(read_body), None, None)
    }

    /// [`Self::request_safe_with_gate`] for a chain that may carry browser
    /// cookies, judged again at every hop (MIK-11441 step 2).
    async fn request_safe_with_rows(
        &self,
        url: &str,
        options: SafeRequestOptions,
        gate: &dyn HopGate,
        sending: Sending,
        browser_rows: Option<&crate::auth::cookies::BrowserRows>,
        carry: Option<&CookieCarry>,
    ) -> Result<SafeFetchResponse> {
        let initial_policy = options.ssrf_policy.clone();
        let redirect_policy = options.ssrf_policy.clone();
        // Each name is looked up off the runtime thread, under a deadline, and
        // the check below runs on those very answers (none for Tor, which
        // resolves nothing here).
        let pre = PreLookup::default();
        let lookup = self.tor_guard().is_none().then_some(&pre);
        self.request_safe_noticed(
            url,
            options,
            move |u: &Url| self.validate_first_url_with(u, &initial_policy, lookup),
            move |u: &Url| self.validate_redirect_hop_with(u, &redirect_policy, lookup),
            HopRules {
                gate,
                read_body: sending.read_body,
                lookup,
                browser_rows,
                carry,
                transport: sending.transport,
                tuning: HopTuning::default(),
                own_jar: sending.jar.as_ref(),
            },
            &mut std::io::stderr(),
        )
        .await
    }

    /// [`Self::request_safe_with_browser_cookies`] for the requests of one visit,
    /// such as a form page and the submit that follows it: `carry` holds what the
    /// chains share, so every hop of every request is judged in the one place.
    ///
    /// The first request reads the cookies of `browser` (none when `None`) for
    /// its URL. From then on the browser's cookies go only to the origin of
    /// that first URL, and are dropped for good at the first hop of any request
    /// that is on another origin; a cookie a response set or cleared is never
    /// replaced by the browser's copy of that name; the cookies the pages set
    /// travel by their own path, `Secure` flag, expiry and origin, never to
    /// another host. A `Cookie` header in `options` is the caller's own and
    /// replaces the import for that request. After an error the carry is not
    /// to be reused: the request that failed may have left it half updated.
    ///
    /// # Errors
    /// The errors of [`Self::request_safe`]; and a client built from
    /// caller-supplied clients, which has no chain jars to share, is refused.
    /// A browser profile that cannot be
    /// read means no cookies, not an error.
    #[doc(hidden)]
    #[instrument(skip_all)]
    pub async fn request_safe_with_cookie_carry(
        &self,
        url: &str,
        mut options: SafeRequestOptions,
        browser: Option<&str>,
        carry: &mut CookieCarry,
    ) -> Result<SafeFetchResponse> {
        if self.safe_client_config.is_none() {
            anyhow::bail!(
                "a client built from caller-supplied clients cannot carry cookies between requests"
            );
        }
        let first_call = !std::mem::replace(&mut carry.state().started, true);
        if first_call && let Some(browser) = browser {
            // A caller's own Cookie header replaces the import for a request, but
            // the visit's first request still reads the rows for the later ones.
            let explicit = options.headers.remove(COOKIE);
            let rows = self.browser_rows_for(url, &mut options, browser);
            if let Some(explicit) = explicit {
                options.headers.insert(COOKIE, explicit);
            }
            let mut state = carry.state();
            state.rows_origin = url.parse::<Url>().ok().map(|first| first.origin());
            state.rows = rows;
        }
        self.request_safe_with_rows(
            url,
            options,
            &NoGate,
            Sending::browser(ReadBody::Always),
            None,
            Some(&*carry),
        )
        .await
    }

    /// [`Self::request_safe`] that also sends the cookies of `browser` (a name
    /// such as `chrome`), each judged on its own at every hop of the chain:
    /// path, `Secure` flag and expiry as a browser applies them, dropped for
    /// good when the chain leaves the origin it started on, and never again
    /// once the server has set or cleared a cookie of the same name.
    ///
    /// A `Cookie` header in `options` is the caller's own and replaces the
    /// import. A client without a chain jar of its own (one built from
    /// caller-supplied clients) selects the cookies once, for the first URL,
    /// and forwards that header on same-origin redirects without judging each
    /// hop again, as [`Self::request_safe`] does with a `Cookie` header.
    ///
    /// # Errors
    /// The errors of [`Self::request_safe`]. A browser profile that cannot be
    /// read means no cookies, not an error.
    #[doc(hidden)]
    pub async fn request_safe_with_browser_cookies(
        &self,
        url: &str,
        mut options: SafeRequestOptions,
        browser: &str,
    ) -> Result<SafeFetchResponse> {
        let rows = self.browser_rows_for(url, &mut options, browser);
        self.request_safe_with_rows(
            url,
            options,
            &NoGate,
            Sending::browser(ReadBody::Always),
            rows.as_ref(),
            None,
        )
        .await
    }

    /// The browser rows for a chain that starts at `url`, or none when the
    /// caller sent a `Cookie` header, the URL or the read fails, or this
    /// client has no chain jar (then the first-URL header goes into
    /// `options` instead, as it did before).
    fn browser_rows_for(
        &self,
        url: &str,
        options: &mut SafeRequestOptions,
        browser: &str,
    ) -> Option<crate::auth::cookies::BrowserRows> {
        if options.headers.contains_key(COOKIE) {
            return None;
        }
        let first: Url = url.parse().ok()?;
        let source = crate::auth::cookies::CookieSource::from_browser_name(browser);
        if self.safe_client_config.is_none() {
            let header = source.header_for_url(&first).ok().filter(|h| !h.is_empty());
            if let Some(value) =
                header.and_then(|h| reqwest::header::HeaderValue::from_str(&h).ok())
            {
                options.headers.insert(COOKIE, value);
            }
            return None;
        }
        match source.rows_for_url(&first) {
            Ok(rows) if !rows.is_empty() => Some(rows),
            Ok(_) => None,
            Err(error) => {
                debug!("Browser cookies not read: {error}");
                None
            }
        }
    }

    /// [`Self::request_safe_gated`] with no gate and the caller's validators
    /// (tests inject their own).
    #[cfg(test)]
    async fn request_safe_with_validators<V, R>(
        &self,
        url: &str,
        options: SafeRequestOptions,
        validate_url: V,
        validate_redirect_target: R,
    ) -> Result<SafeFetchResponse>
    where
        V: Fn(&Url) -> std::result::Result<SocketAddr, crate::error::NabError>,
        R: Fn(&Url) -> std::result::Result<SocketAddr, crate::error::NabError>,
    {
        self.request_safe_to(
            url,
            options,
            validate_url,
            validate_redirect_target,
            &mut std::io::stderr(),
        )
        .await
    }

    /// The redirect loop of [`Self::request_safe`]: every hop is validated,
    /// then admitted by `gate`, then sent. `read_body` says whether the final
    /// body is read. The one-line notice about dropped headers goes to stderr.
    #[cfg(test)]
    pub(crate) async fn request_safe_gated<V, R>(
        &self,
        url: &str,
        options: SafeRequestOptions,
        validate_url: V,
        validate_redirect_target: R,
        gate: &dyn HopGate,
        read_body: ReadBody,
    ) -> Result<SafeFetchResponse>
    where
        V: Fn(&Url) -> std::result::Result<SocketAddr, crate::error::NabError>,
        R: Fn(&Url) -> std::result::Result<SocketAddr, crate::error::NabError>,
    {
        self.request_safe_noticed(
            url,
            options,
            validate_url,
            validate_redirect_target,
            HopRules {
                gate,
                read_body,
                lookup: None,
                browser_rows: None,
                carry: None,
                transport: HopTransport::Browser,
                tuning: HopTuning::default(),
                own_jar: None,
            },
            &mut std::io::stderr(),
        )
        .await
    }

    /// [`Self::request_safe_noticed`] with no gate and the whole body read
    /// (tests that only care about the headers).
    #[cfg(test)]
    async fn request_safe_to<V, R, W>(
        &self,
        url: &str,
        options: SafeRequestOptions,
        validate_url: V,
        validate_redirect_target: R,
        notice_out: &mut W,
    ) -> Result<SafeFetchResponse>
    where
        V: Fn(&Url) -> std::result::Result<SocketAddr, crate::error::NabError>,
        R: Fn(&Url) -> std::result::Result<SocketAddr, crate::error::NabError>,
        W: std::io::Write,
    {
        self.request_safe_noticed(
            url,
            options,
            validate_url,
            validate_redirect_target,
            HopRules::open(),
            notice_out,
        )
        .await
    }

    /// [`Self::request_safe_hops`] with the one-line notice about dropped
    /// headers written to `notice_out`, once, when the request ends, whether
    /// it succeeded or failed.
    async fn request_safe_noticed<V, R, W>(
        &self,
        url: &str,
        options: SafeRequestOptions,
        validate_url: V,
        validate_redirect_target: R,
        rules: HopRules<'_>,
        notice_out: &mut W,
    ) -> Result<SafeFetchResponse>
    where
        V: Fn(&Url) -> std::result::Result<SocketAddr, crate::error::NabError>,
        R: Fn(&Url) -> std::result::Result<SocketAddr, crate::error::NabError>,
        W: std::io::Write,
    {
        let mut dropped = Vec::new();
        let expected = rules.tuning.expected_hop;
        let result = self
            .request_safe_hops_with(
                url,
                options,
                validate_url,
                validate_redirect_target,
                rules,
                &mut dropped,
            )
            .await;
        without_expected(&mut dropped, expected);
        if let Some(notice) = dropped_headers_notice(&dropped) {
            // A failed write of a diagnostic is never worth failing the request.
            let _ = writeln!(notice_out, "{notice}");
        }
        result
    }

    /// [`Self::request_safe_hops_with`] with no gate and the whole body read.
    #[cfg(test)]
    async fn request_safe_hops<V, R>(
        &self,
        url: &str,
        options: SafeRequestOptions,
        validate_url: V,
        validate_redirect_target: R,
        dropped: &mut Vec<DroppedHeaders>,
    ) -> Result<SafeFetchResponse>
    where
        V: Fn(&Url) -> std::result::Result<SocketAddr, crate::error::NabError>,
        R: Fn(&Url) -> std::result::Result<SocketAddr, crate::error::NabError>,
    {
        self.request_safe_hops_with(
            url,
            options,
            validate_url,
            validate_redirect_target,
            HopRules::open(),
            dropped,
        )
        .await
    }

    /// The redirect loop behind [`Self::request_safe`]. `dropped` collects, per
    /// cross-origin hop, the caller headers that were not sent on.
    async fn request_safe_hops_with<V, R>(
        &self,
        url: &str,
        options: SafeRequestOptions,
        validate_url: V,
        validate_redirect_target: R,
        rules: HopRules<'_>,
        dropped: &mut Vec<DroppedHeaders>,
    ) -> Result<SafeFetchResponse>
    where
        V: Fn(&Url) -> std::result::Result<SocketAddr, crate::error::NabError>,
        R: Fn(&Url) -> std::result::Result<SocketAddr, crate::error::NabError>,
    {
        // Before anything else: no lookup, no validation, no gate (MIK-11484).
        self.ensure_route_is_known()?;
        let config = &options.config;
        let mut current_url: Url = url
            .parse()
            .map_err(|e| anyhow::anyhow!("Invalid URL: {e}"))?;

        // Validate initial URL against SSRF deny list. A proxy's own name is
        // refused first, here and for every hop below, whatever approval the
        // client sends under: before any lookup is prepared.
        self.begin_hop(&current_url, &rules).await?;
        let mut pinned_addr = validate_url(&current_url)?;
        debug!("SSRF validation passed for {}", origin_label(&current_url));
        rules.gate.admit(&current_url).await?;

        let mut redirect_count = 0u32;
        let mut method = options.method.clone();
        let mut body = options.body.clone();
        let mut request_headers = options.headers.clone();
        // The caller's own cookies travel with the chain while it stays on
        // the origin it started on; the cookies a hop sets are kept per
        // scheme and port for this one chain, whatever the caller sent.
        // Every Cookie field of the caller, in order, as one list.
        let mut caller_cookie = {
            let fields: Vec<&str> = request_headers
                .get_all(COOKIE)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .collect();
            (!fields.is_empty()).then(|| fields.join("; "))
        };
        // The jars, the browser cookies and the names the server has touched.
        // A chain of a carry takes them from it and updates it as it goes (a
        // touched name when its response arrives, the rows when the chain leaves
        // their origin); a chain on its own starts empty. The browser cookies of a
        // chain (MIK-11441 step 2) are judged again at every hop, dropped for
        // good when the chain leaves its origin, and never used again once the
        // server has set or cleared a cookie of the name.
        let (chain_jars, mut browser_rows, mut touched_names) = match rules.carry {
            Some(carry) if self.safe_client_config.is_some() => {
                let mut state = carry.state();
                let jars = Arc::clone(
                    state
                        .jars
                        .get_or_insert_with(|| Arc::new(ChainJars::by_origin())),
                );
                // The rows belong to the origin of the visit's first request: a
                // chain that starts anywhere else never gets them, nor does a
                // later one.
                if state.rows_origin.as_ref() != Some(&current_url.origin()) {
                    state.rows = None;
                }
                // A caller's own `Cookie` header replaces the import for this
                // chain only; the carry keeps its rows for the next one.
                let rows = if options.headers.contains_key(COOKIE) {
                    None
                } else {
                    state.rows.clone()
                };
                (Some(jars), rows, state.touched.clone())
            }
            _ => {
                let jars = self
                    .safe_client_config
                    .is_some()
                    .then(|| Arc::new(ChainJars::new()));
                let rows = rules.browser_rows.filter(|_| jars.is_some()).cloned();
                (jars, rows, std::collections::HashSet::new())
            }
        };

        loop {
            // A site rule read sends every hop with the client's own jar, as
            // the plain client the rule readers used before did; every other
            // chain has jars of its own, split by scheme and port.
            let hop_jar = match rules.own_jar {
                Some(jar) => Some(Arc::clone(jar)),
                None => chain_jars.as_ref().map(|jars| jars.jar_for(&current_url)),
            };
            let (request_client, pinned) = self.pinned_no_redirect_client(
                &current_url,
                pinned_addr,
                hop_jar.clone(),
                rules.transport,
            )?;
            // The address a failed connection can be blamed on, when the
            // connection really goes to it.
            let resolved = pinned.then_some(pinned_addr);
            let mut hop_headers = request_headers.clone();
            if let Some(jar) = &hop_jar {
                // reqwest adds jar cookies only when no Cookie header is set,
                // so the hop's one header is composed here.
                let from_jar = jar
                    .cookies(&current_url)
                    .and_then(|value| value.to_str().ok().map(str::to_owned));
                let imported = browser_rows
                    .as_ref()
                    .map(|rows| rows.header_for(&current_url, &touched_names))
                    .filter(|header| !header.is_empty());
                let caller = match (caller_cookie.as_deref(), imported) {
                    (Some(literal), Some(imported)) => Some(format!("{literal}; {imported}")),
                    (Some(literal), None) => Some(literal.to_owned()),
                    (None, imported) => imported,
                };
                match compose_cookie_header(caller.as_deref(), from_jar.as_deref())
                    .and_then(|value| reqwest::header::HeaderValue::from_str(&value).ok())
                {
                    Some(value) => {
                        hop_headers.insert(COOKIE, value);
                    }
                    None => {
                        hop_headers.remove(COOKIE);
                    }
                }
            }
            let mut request = request_client
                .request(method.clone(), current_url.as_str())
                .headers(hop_headers);
            // The caller's own time for this hop, over the client's default.
            if let Some(limit) = rules.tuning.total_timeout {
                request = request.timeout(limit);
            }

            // Add Accept header preferring text/markdown (Cloudflare Markdown for Agents)
            if config.prefer_markdown && !request_headers.contains_key(ACCEPT) {
                request = request.header(
                    ACCEPT,
                    "text/markdown, text/html;q=0.9, application/xhtml+xml;q=0.8, */*;q=0.7",
                );
            }

            if let Some(body) = body.clone() {
                request = request.body(body);
            }

            let response = request.send().await.map_err(|error| {
                connect_context(error, resolved, current_url.host_str().unwrap_or_default())
            })?;
            let status = response.status();
            let version = response.version();
            touched_names.extend(set_cookie_names(response.headers()));
            // Recorded at once for every response: a chain that fails part way
            // still leaves the carry knowing the names touched so far.
            if let Some(carry) = rules.carry.filter(|_| chain_jars.is_some()) {
                carry
                    .state()
                    .touched
                    .extend(set_cookie_names(response.headers()));
            }
            info!(
                status = %status,
                version = ?version,
                origin = %origin_label(&current_url),
                "Response received"
            );

            // Handle redirects manually with per-hop SSRF validation. Only the
            // redirecting statuses with a readable Location are followed; any
            // other 3xx (300, 304, a redirect with no Location) is the answer.
            let location = (config.max_redirects > 0
                && matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308))
            .then(|| {
                response
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
            })
            .flatten();
            if let Some(location) = location {
                // Resolve relative redirect against current URL
                let next_url = current_url
                    .join(location)
                    .map_err(|e| anyhow::Error::new(BadLocation(e)))?;

                if self.callers_hop_client && !same_origin(&current_url, &next_url) {
                    // The caller's own hop client may carry default headers nab
                    // cannot see or remove, so the hop is not sent: the redirect
                    // response is the answer, and the notice says so. A hop that
                    // is never taken uses no redirect slot, so this check comes
                    // before the limit check.
                    dropped.push(DroppedHeaders {
                        from: origin_label(&current_url),
                        to: origin_label(&next_url),
                        names: Vec::new(),
                        followed: false,
                    });
                } else {
                    redirect_count += 1;
                    if redirect_count > config.max_redirects {
                        return Err(anyhow::Error::new(TooManyRedirects {
                            limit: config.max_redirects,
                        })
                        .context(format!(
                            "Too many redirects ({redirect_count} > {}): started at {}",
                            config.max_redirects,
                            loggable_url(url)
                        )));
                    }
                    // Validate redirect target against SSRF deny list, then
                    // let the gate admit the hop. A proxy's own name is
                    // refused before the lookup is prepared.
                    self.begin_hop(&next_url, &rules).await?;
                    pinned_addr = validate_redirect_target(&next_url)?;
                    rules.gate.admit(&next_url).await?;
                    debug!(
                        "Redirect hop {redirect_count}: {} -> {}",
                        origin_label(&current_url),
                        origin_label(&next_url)
                    );
                    // A hop that leaves the origin sends none of the caller's
                    // headers on (a 307/308 body keeps only the ones describing it).
                    let resends_body = body.is_some() && !should_redirect_with_get(status, &method);
                    if !same_origin(&current_url, &next_url) {
                        caller_cookie = None;
                        browser_rows = None;
                        if let Some(carry) = rules.carry.filter(|_| chain_jars.is_some()) {
                            carry.state().rows = None;
                        }
                    }
                    if let Some(hop) = drop_caller_headers_cross_origin(
                        &mut request_headers,
                        &current_url,
                        &next_url,
                        resends_body,
                    ) {
                        dropped.push(hop);
                    }

                    if should_redirect_with_get(status, &method) {
                        method = Method::GET;
                        body = None;
                        request_headers.remove(CONTENT_LENGTH);
                        request_headers.remove(CONTENT_TYPE);
                    }

                    current_url = next_url;
                    continue;
                }
            }

            // Boxed: the reader's state (the response, its header list and the
            // body-reading future) would otherwise sit inline in this request
            // loop's future, which every fetch future contains, and push them
            // past clippy's large_futures threshold (16 KiB).
            return Box::pin(safe_response_from(
                response,
                current_url,
                redirect_count,
                config.max_body_size,
                rules.read_body,
            ))
            .await;
        }
    }

    /// The guard of a client that goes through Tor, which resolves names
    /// remotely: nothing here may look a name up for it.
    fn tor_guard(&self) -> Option<&SsrfGuard> {
        self.guard
            .as_ref()
            .filter(|guard| matches!(guard.names, NameCheck::LiteralsOnly))
    }

    /// Whether the name of `url` is looked up here: only where the connection
    /// goes to the address that lookup found (a direct connection, or a name
    /// a `socks4://` or `socks5://` proxy leaves to the client). Through Tor
    /// or a proxy that resolves the name itself only the scheme and an
    /// IP-literal host are checked, and no lookup is made: its answer would
    /// decide nothing and would tell the local resolver which site is being
    /// fetched. A client nab built without a guard (`new()`) decides by the
    /// proxy settings it was built from, `NO_PROXY` and the scheme included,
    /// so a name a proxy carries is left to that proxy; a client made from the
    /// caller's own clients has no route to decide by and always looks the
    /// name up.
    fn looks_names_up(&self, url: &Url) -> bool {
        match (&self.guard, &self.safe_client_config) {
            (Some(guard), _) => guard.names.pins(url),
            (None, Some(config)) => connection_is_pinned(&config.source, url),
            (None, None) => true,
        }
    }

    /// Vet the first URL of a request: the address it will connect to (the
    /// one the connection is pinned to). Through Tor only the scheme and an
    /// IP-literal host are checked, and no name is resolved here.
    #[cfg(test)]
    pub(crate) fn validate_first_url(
        &self,
        url: &Url,
        policy: &SsrfPolicy,
    ) -> std::result::Result<SocketAddr, crate::error::NabError> {
        self.validate_first_url_with(url, policy, None)
    }

    /// Vets the first URL on the answer `lookup` prepared for the name, when
    /// there is one.
    fn validate_first_url_with(
        &self,
        url: &Url,
        policy: &SsrfPolicy,
        lookup: Option<&PreLookup>,
    ) -> std::result::Result<SocketAddr, crate::error::NabError> {
        if !self.looks_names_up(url) {
            return literals_only(url, policy);
        }
        match lookup {
            Some(pre) => ssrf::validate_url_with_lookup(url, policy, |h, p| pre.take(h, p)),
            None => ssrf::validate_url_with_policy(url, policy),
        }
    }

    /// Vet a redirect target the same way.
    #[cfg(test)]
    pub(crate) fn validate_redirect_hop(
        &self,
        url: &Url,
        policy: &SsrfPolicy,
    ) -> std::result::Result<SocketAddr, crate::error::NabError> {
        self.validate_redirect_hop_with(url, policy, None)
    }

    /// Vets a redirect target on the answer `lookup` prepared.
    fn validate_redirect_hop_with(
        &self,
        url: &Url,
        policy: &SsrfPolicy,
        lookup: Option<&PreLookup>,
    ) -> std::result::Result<SocketAddr, crate::error::NabError> {
        if !self.looks_names_up(url) {
            return literals_only(url, policy);
        }
        match lookup {
            Some(pre) => {
                validate_redirect_target_and_pin_with_lookup(url, policy, |h, p| pre.take(h, p))
            }
            None => validate_redirect_target_and_pin_with_policy(url, policy),
        }
    }

    /// The guard's refusal of a proxy's own name for `url`; none on a client
    /// built without a guard. Read by [`Self::begin_hop`] and nowhere else in
    /// the checked request loop.
    fn refuse_proxy_name_of(&self, url: &Url) -> std::result::Result<(), crate::error::NabError> {
        self.guard
            .as_ref()
            .map_or(Ok(()), |guard| guard.refuse_proxy_name(url))
    }

    /// The checked loop's admission of one hop (the first URL or a redirect
    /// target), in one order: refuse a proxy's own name, then, where this
    /// machine looks the name up ([`Self::looks_names_up`]), prepare the
    /// lookup the address policy will judge. A caller of the loop cannot get
    /// the order wrong because it never does either step itself.
    async fn begin_hop(
        &self,
        url: &Url,
        rules: &HopRules<'_>,
    ) -> std::result::Result<(), crate::error::NabError> {
        self.refuse_proxy_name_of(url)?;
        if self.looks_names_up(url) {
            rules.prepare(url).await;
        }
        Ok(())
    }

    /// Get the underlying reqwest client.
    ///
    /// Requests sent on it neither check nor pin their first URL; on a guarded
    /// client over a `socks4://` or `socks5://` proxy nothing vets that
    /// destination. Use `request_safe` for a URL you do not trust.
    #[must_use]
    pub fn inner(&self) -> &Client {
        &self.client
    }

    /// The client a request that carries a credential goes on: the credential
    /// POST's own redirect-free twin, on this client's network path, cookie
    /// store and TLS. For a named session `url` is first approved under the
    /// SSRF policy; a direct connection is then pinned to the approved
    /// address (a request a proxy carries is approved, not pinned: the proxy
    /// resolves the host itself).
    ///
    /// `Ok(None)` means this client cannot carry a credential: it was made
    /// from reqwest clients the caller supplied, whose redirect policy and
    /// default headers are unknown, so the caller sends without one.
    ///
    /// # Errors
    ///
    /// Fails when the SSRF policy refuses `url`; the caller must not send
    /// the request on another route.
    pub(crate) async fn credential_client(&self, url: &Url) -> Result<Option<Client>> {
        let SecretTwin::Built(post) = &self.secret_twin else {
            return Ok(None);
        };
        let pin = self.approve_credential(url).await?;
        post.client(url, pin).map(Some)
    }

    /// The approval of a credential request's first URL, through the one hop
    /// approval ([`SecretPost::admit_hop`]): a proxy's own name is refused,
    /// the name is looked up on an awaited lookup under a deadline, and the
    /// destination is approved. Returns the address the connection must be
    /// pinned to, or `None` when a proxy resolves the name or the client has
    /// no guard of its own. [`Self::credential_client`] and
    /// [`Self::negotiating_credential_client`] both approve through it; a
    /// later change gives both builders the full address list (MIK-11415).
    async fn approve_credential(&self, url: &Url) -> Result<Option<SocketAddr>> {
        let SecretTwin::Built(post) = &self.secret_twin else {
            return Ok(None);
        };
        let lookup = PreLookup::default();
        Ok(post.admit_hop(url, &lookup).await?)
    }

    /// The SSRF policy for a caller that wants to inherit this client's guard:
    /// the policy the client was built with (a guarded client), else the
    /// environment's. A request through the checked path takes its policy from
    /// the options the caller passes, so a caller chooses this explicitly.
    pub(crate) fn ssrf_policy_or_env(&self) -> SsrfPolicy {
        self.guard
            .as_ref()
            .map_or_else(SsrfPolicy::from_env, |guard| guard.policy.clone())
    }

    /// A GET of `url` for a reader of a public site, through the checked
    /// request path: the first URL and every redirect hop are approved on an
    /// awaited lookup (never a blocking lookup inside reqwest's redirect
    /// callback) under this client's own approval (a named session's, else
    /// its SSRF policy), a client built to follow no redirect follows none, and
    /// the body is read under the size cap. A status other than a success is
    /// the answer and its body is not read. Headers are the caller's on top of
    /// the client's browser headers, and the caller's own headers are dropped
    /// on a hop to another origin. A client with a transport of its own sends
    /// no cookie from its jar and keeps none the answer sets; a named
    /// session's transport applies as for any checked request. A body cut at
    /// the cap is for the caller to refuse (`SafeFetchResponse::cap_note`).
    ///
    /// # Errors
    ///
    /// Fails with the SSRF refusal of a hop, or when the request fails.
    pub(crate) async fn get_checked(
        &self,
        url: &str,
        headers: HeaderMap,
    ) -> Result<SafeFetchResponse> {
        self.get_checked_as(url, headers, Sending::browser(NON_SUCCESS_UNREAD))
            .await
    }

    /// [`Self::get_checked`] for a site rule's read: the body of a 4xx or 5xx
    /// answer is not read, and a terminal 3xx answer is.
    ///
    /// Cookies, browser-like client: every hop is sent with this client's own
    /// jar, as the plain client of the old rule readers did. Each hop's
    /// `Cookie` header is chosen from the jar for that hop's address (domain,
    /// path, `Secure`), nothing is fixed for the chain, and each response's
    /// `Set-Cookie` goes into the jar on arrival, so a hop's cookies are kept
    /// for the next read even if a later hop fails. Negotiating client
    /// (`client = "standard"`): none are sent or kept. A named session's hops
    /// use the session's own jar either way.
    pub(crate) async fn get_rule_checked(
        &self,
        url: &str,
        headers: HeaderMap,
        transport: HopTransport,
    ) -> Result<SafeFetchResponse> {
        let mut sending = Sending::browser(READ_UNLESS_ERROR_STATUS);
        sending.transport = transport;
        if transport == HopTransport::Browser {
            sending.jar.clone_from(&self.own_jar);
        }
        self.get_checked_as(url, headers, sending).await
    }

    async fn get_checked_as(
        &self,
        url: &str,
        headers: HeaderMap,
        sending: Sending,
    ) -> Result<SafeFetchResponse> {
        let defaults = SafeFetchConfig::default();
        let options = SafeRequestOptions {
            headers,
            config: SafeFetchConfig {
                max_redirects: if self.follows_redirects() {
                    defaults.max_redirects
                } else {
                    0
                },
                prefer_markdown: false,
                ..defaults
            },
            ssrf_policy: self.ssrf_policy_or_env(),
            ..SafeRequestOptions::default()
        };
        self.send_approved(url, options, sending).await
    }

    /// Carry on a redirect that answered a credentialed request to `from`:
    /// `next` is fetched through [`Self::request_safe`], the guarded redirect
    /// path, with the caller's `headers` (the credential is not among them).
    /// Every hop, the first included, is approved and pinned as a hop of any
    /// guarded request is: by the approval of a named session, by the policy
    /// of a guarded client, otherwise by the policy of the environment. At
    /// most `max_redirects` further hops are followed.
    ///
    /// When `next` is on the origin of `from`, the cookies this client's jar
    /// holds for it (the credentialed response may have set one) go along;
    /// another origin gets none.
    ///
    /// # Errors
    ///
    /// Fails with the SSRF refusal of a hop, or when the request fails.
    pub(crate) async fn continue_redirect(
        &self,
        from: &Url,
        next: &Url,
        mut headers: HeaderMap,
        max_redirects: u32,
    ) -> Result<SafeFetchResponse> {
        if same_origin(from, next) {
            self.seed_cookies(next, &mut headers);
        }
        let options = SafeRequestOptions {
            headers,
            config: SafeFetchConfig {
                max_redirects,
                prefer_markdown: false,
                ..SafeFetchConfig::default()
            },
            ssrf_policy: self.ssrf_policy_or_env(),
            ..SafeRequestOptions::default()
        };
        // An error status decides the caller's result whatever the body does
        // (READ_UNLESS_ERROR_STATUS).
        let read_body = READ_UNLESS_ERROR_STATUS;
        self.send_approved(next.as_str(), options, Sending::browser(read_body))
            .await
    }

    /// Sends `url` through the checked path under the approval this client
    /// has: a named session's own approver when it has one, otherwise the
    /// policy in `options`. The one place that choice is made, for
    /// [`Self::continue_redirect`] and [`Self::get_checked`].
    async fn send_approved(
        &self,
        url: &str,
        options: SafeRequestOptions,
        sending: Sending,
    ) -> Result<SafeFetchResponse> {
        let Some(approve) = self.hop_approver() else {
            return self
                .request_safe_with_rows(url, options, &NoGate, sending, None, None)
                .await;
        };
        // A name is looked up off the runtime thread, under a deadline, and
        // the approver judges that very answer (no lookup for Tor).
        let pre = PreLookup::default();
        let lookup = self.tor_guard().is_none().then_some(&pre);
        self.request_safe_noticed(
            url,
            options,
            |hop: &Url| approve(hop, lookup),
            |hop: &Url| approve(hop, lookup),
            HopRules {
                gate: &NoGate,
                read_body: sending.read_body,
                lookup,
                browser_rows: None,
                carry: None,
                transport: sending.transport,
                tuning: HopTuning::default(),
                own_jar: sending.jar.as_ref(),
            },
            &mut std::io::stderr(),
        )
        .await
    }

    /// Adds the cookies this client's jar holds for `url` to the `Cookie`
    /// header of `headers`, after any the caller set, as one hop of a chain
    /// composes them.
    fn seed_cookies(&self, url: &Url, headers: &mut HeaderMap) {
        let Some(held) = self
            .cookies
            .as_ref()
            .and_then(|store| store.cookies(url))
            .and_then(|value| value.to_str().ok().map(str::to_owned))
        else {
            return;
        };
        let caller = headers
            .get(COOKIE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        if let Some(value) = compose_cookie_header(caller.as_deref(), Some(&held))
            .and_then(|value| reqwest::header::HeaderValue::from_str(&value).ok())
        {
            headers.insert(COOKIE, value);
        }
    }

    /// The approval of this client's own, when it has one: a named session's
    /// (the one its credential POSTs get), or a fixture's in a test.
    fn hop_approver(&self) -> Option<HopApprover> {
        #[cfg(test)]
        if let Some(approve) = &self.fixture_hops {
            return Some(Arc::clone(approve));
        }
        match &self.secret_twin {
            SecretTwin::Built(post) => post.guard.as_ref().map(|hop| {
                let hop = hop.clone();
                Arc::new(move |url: &Url, lookup: Option<&PreLookup>| hop.approve(url, lookup))
                    as HopApprover
            }),
            SecretTwin::Opaque => None,
        }
    }

    /// The credential twin of a rule that asks for HTTP version negotiation
    /// (`request.client = "standard"`): the client built on
    /// [`Self::negotiating_base`], routed like [`Self::credential_client`] and
    /// following no redirect, after the same approval. A client with no transport spec of its own (a named
    /// session, a caller-supplied client) answers as `credential_client` does.
    ///
    /// The destination is approved on one prepared lookup through the one hop
    /// admission ([`SecretPost::admit_hop`]: a proxy's own name is refused
    /// first), and the client is pinned to the approved address wherever nab
    /// resolves the name, as [`Self::credential_client`] pins; its proxy comes
    /// from the client's snapshot. It carries the first approved address; a
    /// later change gives both credential builders the full approved address
    /// list (MIK-11415).
    ///
    /// # Errors
    ///
    /// Fails when the SSRF policy refuses `url`.
    pub(crate) async fn negotiating_credential_client(&self, url: &Url) -> Result<Option<Client>> {
        let Some(spec) = self.safe_client_config.as_ref() else {
            return self.credential_client(url).await;
        };
        let pin = self.approve_credential(url).await?;
        let choice = hop_proxy(&spec.source, url);
        let builder = route_hop(
            Self::negotiating_builder(spec)?,
            choice.as_ref(),
            Some(&Hop { url, pin }),
            self.guard.as_ref().and_then(SsrfGuard::hop_resolver),
        )?;
        let client = builder
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Some(client))
    }

    /// The redirect-free client for one hop of [`Self::request_safe`], pinned
    /// to the address the SSRF check approved. A named session's client has
    /// no transport spec of its own: its hop client is the session's twin
    /// (its profile, cookie store and TLS), pinned the same way (MIK-11286).
    ///
    /// The flag says the connection really goes to `pinned_addr`, so a message
    /// about the connection may name it: nab's own client or a named
    /// session's twin, and only when no proxy carries this URL (a proxy
    /// resolves the host itself; the per-URL matcher is reqwest's, `NO_PROXY`
    /// included). A client made from the caller's own parts (a proxy, Tor)
    /// may reach the host another way, so it never names the address.
    fn pinned_no_redirect_client(
        &self,
        url: &Url,
        pinned_addr: SocketAddr,
        jar: Option<Arc<reqwest::cookie::Jar>>,
        transport: HopTransport,
    ) -> Result<(Client, bool)> {
        anyhow::ensure!(
            url.host_str().is_some(),
            "URL has no host: {}",
            loggable_url(url.as_str())
        );
        match (&self.safe_client_config, &self.secret_twin) {
            (Some(config), _) => Ok((
                config.build_as(
                    transport,
                    reqwest::redirect::Policy::none(),
                    // The negotiating client never had a cookie store.
                    jar.filter(|_| transport == HopTransport::Browser),
                    Some(Hop {
                        url,
                        pin: Some(pinned_addr),
                    }),
                )?,
                connection_is_pinned(&config.source, url),
            )),
            // Only a named session's twin (it has a hop guard); the Tor client
            // keeps its own no-redirect client and cookie jar.
            (None, SecretTwin::Built(post)) if post.guard.is_some() => Ok((
                post.client(url, Some(pinned_addr))?,
                post.guard.as_ref().is_some_and(|guard| guard.pins(url)),
            )),
            (None, _) => Ok((self.no_redirect_client.clone(), false)),
        }
    }
}

/// Whether a connection to `url` really goes to the address nab pinned: when
/// no proxy of the client's snapshot carries the URL, or one that leaves name
/// resolution to the client (socks4, socks5). Any other proxy resolves the
/// host itself, so the pin is not what is dialled.
fn connection_is_pinned(source: &ProxySnapshot, url: &Url) -> bool {
    choice_pins(hop_proxy(source, url).as_ref())
}

/// Test support: whether the environment's proxy would carry a request to
/// the loopback fixtures or to a name nothing resolves, so a test that needs
/// a direct connection stands down, loudly.
#[cfg(test)]
pub(crate) fn environment_proxies_loopback() -> bool {
    let matcher = hyper_util::client::proxy::matcher::Matcher::from_system();
    let carried = ["http://127.0.0.1/", "http://refused.test/"]
        .iter()
        .any(|url| {
            matcher
                .intercept(&url.parse::<http::Uri>().unwrap())
                .is_some()
        });
    if carried {
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED: an environment proxy carries loopback; this test needs a direct connection"
        );
    }
    carried
}

/// Addresses where DNS filters send blocked names. A client that reaches one
/// gets a refused or broken TLS handshake from the filter, which reads like a
/// TLS bug. Each entry needs evidence (MIK-9873: the block host of `AdGuard`,
/// whose reverse name is `dns.adguard-dns.com`).
const DNS_FILTER_SINKHOLES: [std::net::IpAddr; 1] = [std::net::IpAddr::V4(
    std::net::Ipv4Addr::new(94, 140, 14, 33),
)];

/// What to tell the user about a connection that failed, from the address nab
/// resolved the host to (`None`: the connection did not use an address nab
/// knows, as with a proxy, so it claims nothing). Naming the address matters:
/// a DNS filter that sends a blocked name to its own host answers the TLS
/// handshake with an internal-error alert, which reads like a TLS bug.
///
/// `host` is the request's host: an IP literal was never a DNS answer, so a
/// filter cannot be blamed for it and the message only names the address.
fn describe_connect_failure(resolved: Option<SocketAddr>, host: &str) -> Option<String> {
    let addr = resolved?;
    if host
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .is_ok()
    {
        return Some(format!("connecting to {addr} failed"));
    }
    let ip = addr.ip().to_canonical();
    Some(if DNS_FILTER_SINKHOLES.contains(&ip) {
        format!(
            "the name resolved to {ip}, a known DNS-filter block address (AdGuard): \
             your DNS filter probably blocks this site"
        )
    } else {
        format!("the name resolved to {ip}; connecting to {addr} failed")
    })
}

/// Adds [`describe_connect_failure`]'s text to a connect error. The error
/// itself stays in the cause chain, where callers look for it; an error that is
/// not a connect error is returned as it was.
pub(crate) fn connect_context(
    error: reqwest::Error,
    resolved: Option<SocketAddr>,
    host: &str,
) -> anyhow::Error {
    let note = error
        .is_connect()
        .then(|| describe_connect_failure(resolved, host))
        .flatten();
    match note {
        Some(note) => anyhow::Error::new(error).context(note),
        None => anyhow::Error::new(error),
    }
}

/// The check of a URL a Tor client sends: its scheme and, for an IP-literal
/// host, its address. The name of any other host is Tor's to resolve, and the
/// connection is not pinned, so the address returned is a placeholder.
fn literals_only(
    url: &Url,
    policy: &SsrfPolicy,
) -> std::result::Result<SocketAddr, crate::error::NabError> {
    check_redirect_hop(url, policy, false)?;
    Ok(SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
        url.port_or_known_default().unwrap_or(80),
    ))
}

pub(crate) fn validate_redirect_target_and_pin_with_policy(
    url: &Url,
    policy: &SsrfPolicy,
) -> std::result::Result<SocketAddr, crate::error::NabError> {
    validate_redirect_target_and_pin_with_lookup(url, policy, ssrf::blocking_lookup)
}

/// [`validate_redirect_target_and_pin_with_policy`] with the name lookup
/// passed in.
fn validate_redirect_target_and_pin_with_lookup(
    url: &Url,
    policy: &SsrfPolicy,
    lookup: impl FnOnce(&str, u16) -> std::io::Result<Vec<SocketAddr>>,
) -> std::result::Result<SocketAddr, crate::error::NabError> {
    match url.scheme() {
        "http" | "https" => {}
        scheme => {
            return Err(crate::error::NabError::SsrfBlocked(format!(
                "disallowed redirect scheme '{scheme}'"
            )));
        }
    }

    ssrf::validate_url_with_lookup(url, policy, lookup)
}

pub(crate) fn should_redirect_with_get(status: StatusCode, method: &Method) -> bool {
    (status == StatusCode::MOVED_PERMANENTLY
        || status == StatusCode::FOUND
        || status == StatusCode::SEE_OTHER)
        && *method != Method::GET
        && *method != Method::HEAD
}

pub(crate) fn same_origin(left: &Url, right: &Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str().map(str::to_ascii_lowercase)
            == right.host_str().map(str::to_ascii_lowercase)
        && left.port_or_known_default() == right.port_or_known_default()
}

pub(crate) fn strip_cross_origin_redirect_headers(headers: &mut HeaderMap, from: &Url, to: &Url) {
    if same_origin(from, to) {
        return;
    }

    headers.remove(COOKIE);
    headers.remove(AUTHORIZATION);
    headers.remove(PROXY_AUTHORIZATION);
    headers.remove(ORIGIN);
    headers.remove(REFERER);
}

/// A check run on each hop's URL, after that hop's SSRF validation and before
/// the hop is sent (MIK-9896: robots.txt and pacing on the automated paths).
/// An `Err` ends the request and reaches the caller as it is, so a typed
/// error can be told apart from a transport or SSRF failure.
pub(crate) trait HopGate: Send + Sync {
    fn admit<'a>(&'a self, url: &'a Url) -> futures::future::BoxFuture<'a, Result<()>>;
}

/// The gate that admits every hop.
pub(crate) struct NoGate;

impl HopGate for NoGate {
    fn admit<'a>(&'a self, _url: &'a Url) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

/// The body is read only for a success status.
const NON_SUCCESS_UNREAD: ReadBody = ReadBody::UnlessStatus(|status| !status.is_success());

/// Whether the body of the final response is read, which client sends the
/// hops, and, for a site rule read, the client's own jar: the choices of a
/// checked read that are not about the request.
#[derive(Clone)]
struct Sending {
    read_body: ReadBody,
    transport: HopTransport,
    jar: Option<Arc<reqwest::cookie::Jar>>,
}

impl Sending {
    fn browser(read_body: ReadBody) -> Self {
        Self {
            read_body,
            transport: HopTransport::Browser,
            jar: None,
        }
    }
}

/// Whether the body of the final response is read.
#[derive(Clone, Copy)]
pub(crate) enum ReadBody {
    Always,
    /// Not when the status alone decides the caller's result: a stalled
    /// body behind such a status must not change it.
    UnlessStatus(fn(StatusCode) -> bool),
}

/// An error status (4xx or 5xx) decides the caller's result whatever the body
/// does, so a body that cannot be read never hides a 401, 403 or 429. One rule
/// for every reader of a continued or direct answer (MIK-11461).
pub(crate) const READ_UNLESS_ERROR_STATUS: ReadBody =
    ReadBody::UnlessStatus(|status| status.is_client_error() || status.is_server_error());

/// The final answer of a request, read under the size cap: its content type,
/// its headers and its body (cut at `max_body_size`, with `truncated` saying
/// so), as one [`SafeFetchResponse`]. The one place a guarded answer is read,
/// shared by [`AcceleratedClient::request_safe`] and by a reader that sent its
/// own request (the GitHub README). It only reads: it does not refuse a cut
/// or partial answer. The caller decides, by [`SafeFetchResponse::cap_note`],
/// which says so for a body cut at the cap and for a 206 that does not prove
/// it holds the whole file. `url` is the URL the answer came
/// from (after any redirect reqwest followed itself); `redirect_count` counts
/// the redirects this chain followed (0 for a single request).
pub(crate) async fn safe_response_from(
    response: Response,
    url: Url,
    redirect_count: u32,
    max_body_size: usize,
    read_body: ReadBody,
) -> Result<SafeFetchResponse> {
    let status = response.status();
    let version = response.version();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();
    let headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("<binary>").to_string()))
        .collect();
    // Read the body under the size cap, unless the status alone decides what
    // the caller does and a stalled body must not change it.
    let (body, truncated) = match read_body {
        ReadBody::UnlessStatus(skip) if skip(status) => (Bytes::new(), false),
        _ => read_body_capped(response, max_body_size).await?,
    };
    Ok(SafeFetchResponse {
        status,
        version,
        url,
        content_type,
        headers,
        body,
        truncated,
        redirect_count,
    })
}

/// What a request's redirect loop does at each hop and at the end: the gate
/// that admits a hop, and whether the final body is read.
#[derive(Clone, Copy)]
struct HopRules<'a> {
    gate: &'a dyn HopGate,
    read_body: ReadBody,
    /// The lookups run ahead of each hop's check, when the request resolves
    /// names here at all (not through Tor).
    lookup: Option<&'a PreLookup>,
    /// The browser cookies this chain may carry, judged again at every hop
    /// (MIK-11441 step 2); none for a request that sends none.
    browser_rows: Option<&'a crate::auth::cookies::BrowserRows>,
    /// What this chain shares with the requests before and after it (a form
    /// page and its submit); none for a request that stands alone.
    carry: Option<&'a CookieCarry>,
    /// The client that sends each hop.
    transport: HopTransport,
    /// What the caller changed for this request's hops; none for the rest.
    tuning: HopTuning,
    /// The client's own jar, for a site rule read: every hop is sent with it,
    /// so each hop's cookies are chosen from it for that hop's address and
    /// each response's cookies go into it on arrival. None for the rest.
    own_jar: Option<&'a Arc<reqwest::cookie::Jar>>,
}

impl HopRules<'_> {
    /// Looks the name of `url` up, if this request resolves names here.
    async fn prepare(&self, url: &Url) {
        if let Some(lookup) = self.lookup {
            lookup.prepare(url).await;
        }
    }
}

/// How long one name lookup may take: past it the name is refused.
const LOOKUP_DEADLINE: Duration = ssrf::LOOKUP_DEADLINE;

/// The answer of the one name lookup a hop's check is about to use. The
/// lookup runs on its own thread under a permit of a process-wide pool and
/// [`LOOKUP_DEADLINE`] (see [`ssrf::lookup_within`]), so a slow or dead
/// resolver neither stalls the runtime nor outlasts the caller's deadline nor
/// piles up threads; the SSRF check then runs on this very answer and the
/// connection is pinned to the address that check approved: one lookup per
/// hop, and the checked address is the dialled one.
/// What a hop's lookup found: the name and port asked, and the answer.
type Prepared = (String, u16, std::io::Result<Vec<SocketAddr>>);

pub(crate) struct PreLookup {
    pool: Arc<tokio::sync::Semaphore>,
    slot: std::sync::Mutex<Option<Prepared>>,
}

impl Default for PreLookup {
    fn default() -> Self {
        Self::with_pool(Arc::clone(ssrf::lookup_pool()))
    }
}

impl PreLookup {
    /// A lookup that draws its permits from `pool` (tests use their own).
    fn with_pool(pool: Arc<tokio::sync::Semaphore>) -> Self {
        Self {
            pool,
            slot: std::sync::Mutex::new(None),
        }
    }

    /// Looks the name of `url` up, off the runtime thread and under the
    /// lookup deadline, and holds the answer for the check that follows.
    pub(crate) async fn prepare(&self, url: &Url) {
        self.prepare_within(url, LOOKUP_DEADLINE).await;
    }

    /// [`Self::prepare`] with the deadline passed in.
    async fn prepare_within(&self, url: &Url, deadline: Duration) {
        // An IP literal needs no lookup; a scheme the check refuses gets none.
        let Some(url::Host::Domain(name)) = url.host() else {
            return;
        };
        if !matches!(url.scheme(), "http" | "https") {
            return;
        }
        let port = url.port_or_known_default().unwrap_or(443);
        let host = name.to_owned();
        let answer = ssrf::lookup_within(&self.pool, host.clone(), port, deadline).await;
        *self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((host, port, answer));
    }

    /// The lookup a check asks for: the answer prepared for this name. A name
    /// nothing prepared is refused: the check never falls back to a lookup on
    /// the runtime thread.
    fn take(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        let mut slot = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match slot.take() {
            Some((name, asked, answer)) if name.eq_ignore_ascii_case(host) && asked == port => {
                answer
            }
            other => {
                *slot = other;
                Err(std::io::Error::other(format!(
                    "no lookup was prepared for {host}:{port}"
                )))
            }
        }
    }
}

impl HopRules<'static> {
    /// Every hop admitted, the whole body read.
    #[cfg(test)]
    fn open() -> Self {
        Self {
            gate: &NoGate,
            read_body: ReadBody::Always,
            lookup: None,
            browser_rows: None,
            carry: None,
            transport: HopTransport::Browser,
            tuning: HopTuning::default(),
            own_jar: None,
        }
    }
}

/// More redirects than the request allowed.
#[derive(Debug, thiserror::Error)]
#[error("Too many redirects (more than {limit})")]
pub(crate) struct TooManyRedirects {
    pub limit: u32,
}

/// A redirect whose `Location` cannot be resolved against the current URL. It
/// holds the parser's error and nothing of the value: a `Location` can carry
/// credentials in its query, and this error reaches users and logs.
#[derive(Debug, thiserror::Error)]
#[error("Invalid redirect URL: {0}")]
pub(crate) struct BadLocation(url::ParseError);

/// The caller headers one cross-origin redirect hop did not send on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DroppedHeaders {
    /// Origin the redirect left, as `scheme://host[:port]`.
    pub(crate) from: String,
    /// Origin the redirect went to, as `scheme://host[:port]`.
    pub(crate) to: String,
    /// Header names only, lower-case, each once.
    pub(crate) names: Vec<String>,
    /// `false` when the redirect was not followed at all (the answer is the
    /// redirect response itself).
    pub(crate) followed: bool,
}

/// `scheme://host[:port]` of `url`, with no userinfo, path or query (a query
/// can hold a signed token).
pub(crate) fn origin_label(url: &Url) -> String {
    url.origin().ascii_serialization()
}

/// A URL as a log line may show it: the origin, or `[url]` when it does not
/// parse or has no origin. The path and query can hold a token (MIK-11395 S6c).
pub(crate) fn loggable_url(url: &str) -> String {
    let Ok(parsed) = url.parse::<Url>() else {
        return "[url]".to_owned();
    };
    let origin = origin_label(&parsed);
    if origin == "null" {
        "[url]".to_owned()
    } else {
        origin
    }
}

/// A client made by `AcceleratedClient::from_client` is refused on the checked
/// path: it holds one supplied client whose route nab cannot read. A type of
/// its own, so a caller selects this case by type and not by the message text.
#[derive(Debug)]
pub(crate) struct RouteUnknown;

impl std::fmt::Display for RouteUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "This client was made with AcceleratedClient::from_client, so nab cannot tell \
             which route the supplied client takes, and a checked request would go out on a \
             separate client that does not use it (a proxy of the supplied client would be \
             bypassed). Build the client with AcceleratedClient::from_clients and a \
             redirect-free hop client on the same route, or with another nab constructor",
        )
    }
}

impl std::error::Error for RouteUnknown {}

/// Whether `error`, or anything it wraps, is an SSRF refusal.
pub(crate) fn is_ssrf_refusal(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<crate::error::NabError>(),
            Some(crate::error::NabError::SsrfBlocked(_))
        )
    })
}

/// `error` from [`AcceleratedClient::continue_redirect`], for a message that
/// names the target's `origin` only: the query of the target may hold a
/// signature, and the causes of a failed request quote the URL. An SSRF
/// refusal keeps its type.
pub(crate) fn redirect_failure(error: anyhow::Error, origin: &str) -> anyhow::Error {
    if is_ssrf_refusal(&error) {
        return error;
    }
    if error
        .chain()
        .any(<dyn std::error::Error + 'static>::is::<TooManyRedirects>)
    {
        return anyhow::anyhow!("too many redirects after the redirect target at {origin}");
    }
    anyhow::anyhow!("request failed for the redirect target at {origin}")
}

/// On a hop that leaves the origin (any change of scheme, host or port), drop
/// every caller-supplied header and say which. `keeps_body` is true when the
/// hop resends a body: then Content-Type and Content-Encoding, which describe
/// it, stay, and Content-Length is left for the outgoing body to set.
pub(crate) fn drop_caller_headers_cross_origin(
    headers: &mut HeaderMap,
    from: &Url,
    to: &Url,
    keeps_body: bool,
) -> Option<DroppedHeaders> {
    if same_origin(from, to) {
        return None;
    }
    let present: Vec<_> = headers.keys().cloned().collect();
    let mut names = Vec::new();
    for name in present {
        if keeps_body && (name == CONTENT_TYPE || name == CONTENT_ENCODING) {
            continue;
        }
        headers.remove(&name);
        names.push(name.as_str().to_string());
    }
    names.sort();
    (!names.is_empty()).then(|| DroppedHeaders {
        from: origin_label(from),
        to: origin_label(to),
        names,
        followed: true,
    })
}

/// The one stderr line for a request's redirects that cost headers or were
/// refused: dropped caller headers on a cross-origin hop, and a cross-origin
/// redirect not followed on a caller's own hop client. `None` when neither
/// happened. Names and origins only, never values.
pub(crate) fn dropped_headers_notice(dropped: &[DroppedHeaders]) -> Option<String> {
    if dropped.is_empty() {
        return None;
    }
    let sent: Vec<String> = dropped
        .iter()
        .filter(|d| d.followed)
        .map(|d| format!("from {} to {}: {}", d.from, d.to, d.names.join(", ")))
        .collect();
    let refused: Vec<String> = dropped
        .iter()
        .filter(|d| !d.followed)
        .map(|d| {
            format!(
                "the redirect from {} to {} was not followed: this client carries \
                 default headers nab cannot remove",
                d.from, d.to
            )
        })
        .collect();
    let mut parts = Vec::new();
    if !sent.is_empty() {
        parts.push(format!(
            "these request headers were not sent after the redirect {}",
            sent.join("; and after the redirect ")
        ));
    }
    parts.extend(refused);
    Some(format!("note: {}", parts.join("; ")))
}

/// Configuration for [`AcceleratedClient::fetch_safe`].
#[derive(Debug, Clone)]
pub struct SafeFetchConfig {
    /// Maximum number of redirect hops to follow.
    pub max_redirects: u32,
    /// Maximum response body size in bytes before truncation.
    pub max_body_size: usize,
    /// Send `Accept: text/markdown` to prefer Cloudflare Markdown for Agents.
    pub prefer_markdown: bool,
}

impl Default for SafeFetchConfig {
    fn default() -> Self {
        Self {
            max_redirects: DEFAULT_MAX_REDIRECTS,
            max_body_size: DEFAULT_MAX_BODY_SIZE,
            prefer_markdown: true,
        }
    }
}

/// Request options for [`AcceleratedClient::request_safe`].
#[derive(Debug, Clone)]
pub struct SafeRequestOptions {
    /// HTTP method to use for the first request.
    pub method: Method,
    /// Request headers to send.
    pub headers: HeaderMap,
    /// Optional request body.
    pub body: Option<Bytes>,
    /// Shared redirect/body/accept behavior.
    pub config: SafeFetchConfig,
    /// SSRF policy applied to the initial URL and every redirect hop.
    ///
    /// Defaults to [`SsrfPolicy::deny_all`] — the locked-down behaviour that
    /// blocks all private/internal ranges. The fetch boundary (CLI / MCP)
    /// replaces this with an env-/flag-derived policy when the user opts in to
    /// reaching private addresses (issue #107).
    pub ssrf_policy: SsrfPolicy,
}

impl Default for SafeRequestOptions {
    fn default() -> Self {
        Self {
            method: Method::GET,
            headers: HeaderMap::new(),
            body: None,
            config: SafeFetchConfig::default(),
            ssrf_policy: SsrfPolicy::deny_all(),
        }
    }
}

/// Response from [`AcceleratedClient::fetch_safe`].
#[derive(Debug)]
pub struct SafeFetchResponse {
    /// HTTP status code.
    pub status: StatusCode,
    /// HTTP protocol version used for the final response.
    pub version: reqwest::Version,
    /// Final URL after redirects.
    pub url: Url,
    /// Content-Type header value.
    pub content_type: String,
    /// All response headers.
    pub headers: Vec<(String, String)>,
    /// Response body (capped at `max_body_size`).
    pub body: Bytes,
    /// `true` when bytes beyond `max_body_size` were read and discarded, so
    /// `body` is incomplete. A body that ends exactly at the cap is `false`.
    pub truncated: bool,
    /// Number of redirects followed.
    pub redirect_count: u32,
}

impl SafeFetchResponse {
    /// Returns the body as text, decoded by the byte-order mark or the charset
    /// of the `Content-Type` header (UTF-8 when neither says otherwise); a
    /// byte that does not decode becomes U+FFFD.
    pub fn text_lossy(&self) -> String {
        crate::content::charset::decode_body(&self.body, &self.content_type).into_owned()
    }

    /// Returns `true` if the Content-Type indicates markdown
    /// (Cloudflare Markdown for Agents responded with `text/markdown`).
    pub fn is_markdown(&self) -> bool {
        self.content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("text/markdown")
    }
}

/// Warning text for a body that stopped at the download cap after `received`
/// bytes; callers show it only when the reader reported a truncation.
#[must_use]
pub fn truncation_note(received: usize) -> String {
    format!(
        "TRUNCATED: the download stopped at the {received}-byte cap; \
         the content below is incomplete"
    )
}

/// Puts a truncation warning, when there is one, ahead of the text a reader
/// will see; without a note the text passes through untouched.
#[must_use]
pub fn prefix_truncation_note(text: String, note: Option<&str>) -> String {
    match note {
        Some(note) => format!("[{note}]\n\n{text}"),
        None => text,
    }
}

impl SafeFetchResponse {
    /// Warning for a body that is not the whole representation, or `None`
    /// when it is whole.
    ///
    /// Two causes, one note: the download stopped at the size cap
    /// (`truncated`), or the server answered `206 Partial Content`. A 206 is
    /// partial unless a single valid `bytes` `Content-Range` proves that it
    /// covers the whole representation and the retained body has exactly that
    /// length; multipart, missing, malformed, non-`bytes` and unknown-total
    /// ranges all count as partial. When both causes apply the note says both.
    #[must_use]
    pub fn cap_note(&self) -> Option<String> {
        download_note(
            self.status,
            &self.content_type,
            &self.headers,
            self.body.len(),
            self.truncated,
        )
    }
}

/// [`SafeFetchResponse::cap_note`] from only the fields it reads
/// (`received` is the retained body length).
fn download_note(
    status: StatusCode,
    content_type: &str,
    headers: &[(String, String)],
    received: usize,
    truncated: bool,
) -> Option<String> {
    let partial = (status == StatusCode::PARTIAL_CONTENT)
        .then(|| partial_range(content_type, headers, received))
        .flatten();
    match (partial, truncated) {
        (None, false) => None,
        (None, true) => Some(truncation_note(received)),
        (Some(range), false) => Some(format!(
            "PARTIAL: the server returned {range}; the content below is incomplete"
        )),
        (Some(range), true) => Some(format!(
            "PARTIAL and TRUNCATED: the server returned {range}, and the download stopped \
             at the {received}-byte cap; the content below is incomplete"
        )),
    }
}

/// What a 206 response covers, or `None` when its `Content-Range` proves it
/// holds the whole representation.
fn partial_range(
    content_type: &str,
    headers: &[(String, String)],
    received: usize,
) -> Option<String> {
    let unverifiable = || "a 206 whose Content-Range cannot be verified".to_string();
    let is_multipart = content_type
        .trim()
        .to_ascii_lowercase()
        .starts_with("multipart/byteranges");
    let Some(header) = single_header(headers, "content-range").filter(|_| !is_multipart) else {
        return Some(unverifiable());
    };
    let Some((first, last, total)) = parse_bytes_content_range(header) else {
        return Some(unverifiable());
    };
    // Content-Range counts encoded (wire) bytes while the body is decoded.
    // reqwest's decoder removes Content-Length whenever it decodes, so a
    // surviving single Content-Length proves the retained bytes are wire
    // bytes; without it neither coverage nor a kept range can be stated.
    let Some(wire_len) = single_header(headers, "content-length").and_then(parse_digits) else {
        return Some(unverifiable());
    };
    let retained = u64::try_from(received).unwrap_or(u64::MAX);
    if wire_len == retained
        && total.is_some_and(|t| first == 0 && last.checked_add(1) == Some(t) && retained == t)
    {
        return None;
    }
    let of = total.map_or_else(|| "an unknown total".to_string(), |t| format!("{t}"));
    if retained == 0 {
        return Some(format!(
            "no bytes of the stated range {first}-{last} of {of} (a 206)"
        ));
    }
    // Say what was kept: the stated end, clamped to the retained body.
    let end = last.min(first.saturating_add(retained - 1));
    Some(format!("bytes {first}-{end} of {of} (a 206)"))
}

/// The value of header `name` when it appears exactly once.
fn single_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let mut values = headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str());
    match (values.next(), values.next()) {
        (Some(value), None) => Some(value),
        _ => None,
    }
}

/// `bytes FIRST-LAST/TOTAL` (TOTAL may be `*`), the only `Content-Range` form
/// that can prove coverage: digits only, no inner spaces, `first <= last`,
/// and `last < total` when the total is known. Anything else is `None`.
fn parse_bytes_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let value = value.trim();
    let rest = value
        .get(..6)
        .filter(|unit| unit.eq_ignore_ascii_case("bytes "))
        .map(|_| &value[6..])?;
    let (span, total) = rest.split_once('/')?;
    let (first, last) = span.split_once('-')?;
    let (first, last) = (parse_digits(first)?, parse_digits(last)?);
    let total = match total {
        "*" => None,
        digits => Some(parse_digits(digits)?),
    };
    (first <= last && total.is_none_or(|t| last < t)).then_some((first, last, total))
}

/// A non-empty run of ASCII digits as a number; signs and spaces are refused.
fn parse_digits(s: &str) -> Option<u64> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

/// Reads a response body up to `max_size` bytes.
///
/// Reads the body in chunks via streaming to avoid allocating the entire
/// response in memory before checking the size. If the body exceeds
/// `max_size`, it is truncated and a warning is logged. The flag is `true`
/// only when data beyond `max_size` actually arrived, so a body that ends
/// exactly at the cap is whole, and the answer does not depend on
/// `Content-Length` (encoded bytes) while the bytes read are decoded.
pub async fn read_body_capped(response: Response, max_size: usize) -> Result<(Bytes, bool)> {
    // Use content-length hint for early rejection if available
    // Truncation acceptable: content_length is used only as a size hint for logging
    #[allow(clippy::cast_possible_truncation)]
    if let Some(len) = response.content_length()
        && len as usize > max_size
    {
        // The advertised length is the server's number: the cap alone is logged.
        warn!(max_size, "Response body exceeds size cap; will truncate");
    }

    // Read body in chunks to avoid OOM on huge responses
    let mut body = Vec::with_capacity(max_size.min(1024 * 1024)); // Pre-alloc max 1MB
    let mut truncated = false;
    let mut stream = response;
    while let Some(chunk) = stream.chunk().await? {
        let take = chunk.len().min(max_size - body.len());
        body.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            warn!(max_size, "Response body truncated at size cap");
            truncated = true;
            break;
        }
    }

    Ok((Bytes::from(body), truncated))
}

/// A body larger than the cap that applied to it: the typed refusal of
/// [`read_bytes_capped`], [`read_bytes_capped_to`] and [`read_text_capped`].
/// `cap` is that cap, [`DEFAULT_MAX_BODY_SIZE`] unless the caller named another.
/// A caller that must tell a
/// size refusal from another failure downcasts to this, never matches the
/// message (MIK-11469). Its text names the cap and says none of the answer
/// was kept (the partial-content note says the content is incomplete).
#[derive(Debug)]
pub(crate) struct BodyTooLarge {
    pub(crate) cap: usize,
}

impl std::fmt::Display for BodyTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A refused read returns no content, so the note must not promise any
        // (the partial-content note says "the content below is incomplete").
        write!(
            f,
            "TRUNCATED: the download stopped at the {}-byte cap; the answer was \
             larger than that and none of it was kept",
            self.cap
        )
    }
}

impl std::error::Error for BodyTooLarge {}

/// The body of `response` under the size cap; a longer body is refused with
/// [`BodyTooLarge`]. A read error carries no URL, which may hold a form's
/// fields or a token. The body is counted as it arrives: a body with no
/// `Content-Length` that never ends is refused as soon as ONE byte past the cap
/// has arrived, not waited for to its end. A body that stalls at exactly the
/// cap is not yet over it: the read keeps waiting (for another byte, the end,
/// or the client's timeout).
pub(crate) async fn read_bytes_capped(response: Response) -> Result<Bytes> {
    read_bytes_capped_to(response, DEFAULT_MAX_BODY_SIZE).await
}

/// [`read_bytes_capped`] under a cap the caller names: for the one payload
/// that is known to be larger than a page (a Google export, which the
/// extractor parses in memory anyway). The refusal names the cap that applied.
pub(crate) async fn read_bytes_capped_to(response: Response, cap: usize) -> Result<Bytes> {
    let (body, truncated) = read_body_capped(response, cap).await.map_err(without_url)?;
    if truncated {
        return Err(BodyTooLarge { cap }.into());
    }
    Ok(body)
}

/// [`read_bytes_capped`] decoded by the one page rule
/// ([`crate::content::charset::decode_body`]): a byte-order mark, else the
/// charset of the `Content-Type`, else UTF-8. The `Content-Type` is taken
/// before the body is consumed: the decode needs it.
pub(crate) async fn read_text_capped(response: Response) -> Result<String> {
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let bytes = read_bytes_capped(response).await?;
    Ok(crate::content::charset::decode_body(&bytes, &content_type).into_owned())
}

/// The JSON body of `response` under the size cap, parsed from the capped
/// bytes. A text decode first would replace a malformed byte before the parser
/// saw it. A parse error names the cap or the JSON problem, never the URL.
pub(crate) async fn read_json_capped<T: serde::de::DeserializeOwned>(
    response: Response,
) -> Result<T> {
    let bytes = read_bytes_capped(response).await?;
    let json = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    serde_json::from_slice(json)
        .map_err(|error| anyhow::anyhow!("The response body is not the expected JSON: {error}"))
}

/// The body of a JSON answer as text, under the size cap, for a caller that
/// parses `&str`. JSON is UTF-8, so a byte that is not is an error here, not
/// a U+FFFD that [`read_text_capped`] would put in its place.
pub(crate) async fn read_json_text_capped(response: Response) -> Result<String> {
    let bytes = read_bytes_capped(response).await?;
    let json = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    String::from_utf8(json.to_vec())
        .map_err(|error| anyhow::anyhow!("The response body is not valid UTF-8: {error}"))
}

/// `error` with the request URL taken out of a `reqwest::Error` that is in its
/// chain (the URL may hold a form's fields or a token). The error is replaced
/// by that `reqwest::Error`, so any context wrapped around it is dropped; an
/// error without one is returned unchanged.
///
/// With reqwest 0.13.5 this does nothing on the capped-read path: the body is
/// read with `Response::chunk`, whose errors carry no URL (`bytes` and `text`
/// attach it). It stays as a second guard, for a later reqwest that changes
/// `chunk` or a switch of the read to `bytes`.
fn without_url(error: anyhow::Error) -> anyhow::Error {
    match error.downcast::<reqwest::Error>() {
        Ok(error) => error.without_url().into(),
        Err(error) => error,
    }
}

impl Default for AcceleratedClient {
    fn default() -> Self {
        Self::new().expect("Failed to create default client")
    }
}

#[cfg(test)]
fn loopback_url_allowed_for_tests(
    url: &Url,
) -> std::result::Result<SocketAddr, crate::error::NabError> {
    use std::net::{IpAddr, Ipv4Addr};

    match url.host() {
        Some(url::Host::Ipv4(ip)) if ip.is_loopback() => Ok(SocketAddr::new(
            IpAddr::V4(ip),
            url.port_or_known_default().unwrap_or(80),
        )),
        Some(url::Host::Domain("localhost")) => Ok(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            url.port_or_known_default().unwrap_or(80),
        )),
        _ => ssrf::validate_url(url),
    }
}

/// Test seam: [`loopback_url_allowed_for_tests`] for a redirect hop, which
/// also refuses every scheme but http and https. Every other destination goes
/// to the SSRF policy.
#[cfg(test)]
fn loopback_redirect_allowed_for_tests(
    url: &Url,
) -> std::result::Result<SocketAddr, crate::error::NabError> {
    match url.scheme() {
        "http" | "https" => loopback_url_allowed_for_tests(url),
        scheme => Err(crate::error::NabError::SsrfBlocked(format!(
            "disallowed redirect scheme '{scheme}'"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MIK-11441 1b-3: a hop that leaves https for http is refused when the
    /// client carries a browser cookie (the HTTP client keeps `Cookie` when the
    /// host and the explicit port stay the same). RED before: the stub says no.
    #[test]
    fn a_scheme_downgrade_hop_is_detected() {
        let url = |s: &str| Url::parse(s).unwrap();
        for (from, to, expect) in [
            ("https://h.test:8080/a", "http://h.test:8080/b", true),
            ("https://h.test/a", "http://h.test/b", true),
            ("https://h.test/a", "https://h.test/b", false),
            ("http://h.test/a", "http://h.test/b", false),
            ("http://h.test/a", "https://h.test/b", false),
        ] {
            assert_eq!(
                is_https_to_http(&url(from), &url(to)),
                expect,
                "{from} {to}"
            );
        }
    }

    #[test]
    fn prefix_truncation_note_brackets_the_note_or_leaves_text_alone() {
        assert_eq!(
            prefix_truncation_note("body".to_string(), Some("cut")),
            "[cut]\n\nbody"
        );
        assert_eq!(prefix_truncation_note("body".to_string(), None), "body");
    }

    #[test]
    fn cap_note_follows_the_truncated_flag_not_the_length() {
        let response = |truncated: bool| SafeFetchResponse {
            status: StatusCode::OK,
            version: reqwest::Version::HTTP_11,
            url: "http://example.test/".parse().unwrap(),
            content_type: "application/pdf".to_string(),
            headers: vec![],
            body: Bytes::from_static(b"0123456789"),
            truncated,
            redirect_count: 0,
        };
        let note = response(true).cap_note().unwrap();
        assert!(
            note.contains("TRUNCATED") && note.contains("10-byte cap"),
            "{note}"
        );
        assert!(response(false).cap_note().is_none());
    }

    /// A response with the given status, `Content-Range` and body length, as
    /// an undecoded body arrives: its `Content-Length` is the body length.
    fn ranged(
        status: u16,
        content_type: &str,
        content_range: Option<&str>,
        body_len: usize,
        truncated: bool,
    ) -> SafeFetchResponse {
        let mut headers = vec![("content-length".to_string(), body_len.to_string())];
        headers.extend(content_range.map(|value| ("content-range".to_string(), value.to_string())));
        SafeFetchResponse {
            status: StatusCode::from_u16(status).unwrap(),
            version: reqwest::Version::HTTP_11,
            url: "http://example.test/".parse().unwrap(),
            content_type: content_type.to_string(),
            headers,
            body: Bytes::from(vec![b'x'; body_len]),
            truncated,
            redirect_count: 0,
        }
    }

    #[test]
    fn a_content_range_that_is_not_strictly_well_formed_cannot_be_verified() {
        let cases = [
            ("signed first byte", "bytes +0-99/100", 100),
            ("signed total", "bytes 0-99/+100", 100),
            ("spaces inside the span", "bytes 0 - 99/100", 100),
            ("trailing junk", "bytes 0-99/100 junk", 100),
            ("last byte at the total", "bytes 0-100/100", 101),
        ];
        for (label, range, len) in cases {
            let note = ranged(206, "application/pdf", Some(range), len, false).cap_note();
            assert!(
                note.as_deref()
                    .is_some_and(|n| n.contains("cannot be verified")),
                "{label}: {note:?}"
            );
        }
    }

    #[test]
    fn a_206_with_two_content_ranges_cannot_be_verified() {
        let mut response = ranged(206, "application/pdf", Some("bytes 0-99/100"), 100, false);
        response
            .headers
            .push(("content-range".to_string(), "bytes 0-49/100".to_string()));
        let note = response.cap_note();
        assert!(
            note.as_deref()
                .is_some_and(|n| n.contains("cannot be verified")),
            "{note:?}"
        );
    }

    #[test]
    fn a_206_that_kept_no_bytes_says_so() {
        let note = ranged(206, "application/pdf", Some("bytes 0-99/1000"), 0, false)
            .cap_note()
            .unwrap();
        assert!(note.contains("no bytes"), "{note}");
        assert!(!note.contains("0-0"), "{note}");
    }

    #[test]
    fn a_206_that_proves_whole_coverage_is_not_partial() {
        let whole = ranged(
            206,
            "application/pdf",
            Some("bytes 0-999/1000"),
            1000,
            false,
        );
        assert_eq!(whole.cap_note(), None);
    }

    #[test]
    fn every_other_206_is_partial() {
        let cases = [
            (
                "a slice",
                ranged(206, "application/pdf", Some("bytes 0-99/1000"), 100, false),
            ),
            (
                "retained length disagrees",
                ranged(206, "application/pdf", Some("bytes 0-999/1000"), 500, false),
            ),
            (
                "unknown total",
                ranged(206, "application/pdf", Some("bytes 0-99/*"), 100, false),
            ),
            (
                "no Content-Range",
                ranged(206, "application/pdf", None, 100, false),
            ),
            (
                "malformed range",
                ranged(
                    206,
                    "application/pdf",
                    Some("bytes zero-99/1000"),
                    100,
                    false,
                ),
            ),
            (
                "non-bytes unit",
                ranged(206, "application/pdf", Some("items 0-9/10"), 10, false),
            ),
            (
                "multipart",
                ranged(
                    206,
                    "multipart/byteranges; boundary=abc",
                    Some("bytes 0-999/1000"),
                    1000,
                    false,
                ),
            ),
        ];
        for (label, response) in cases {
            let note = response.cap_note();
            assert!(
                note.as_deref().is_some_and(|n| n.contains("PARTIAL")),
                "{label}: {note:?}"
            );
        }
    }

    #[test]
    fn a_200_is_never_partial() {
        assert_eq!(
            ranged(200, "application/pdf", None, 100, false).cap_note(),
            None
        );
    }

    #[test]
    fn a_cut_206_gets_one_note_with_both_facts_and_a_clamped_end_byte() {
        // The server sent bytes 0-999 of 5000; the cap kept only 400 of them.
        let note = ranged(206, "application/pdf", Some("bytes 0-999/5000"), 400, true)
            .cap_note()
            .unwrap();
        assert!(
            note.contains("PARTIAL") && note.contains("TRUNCATED"),
            "{note}"
        );
        assert!(note.contains("0-399") && !note.contains("0-999"), "{note}");
    }

    /// Serves `body` (already encoded, with `extra` headers) and fetches it
    /// through `request_safe` with the given body cap.
    async fn fetch_capped(body: Vec<u8>, extra: &[(&str, &str)], cap: usize) -> SafeFetchResponse {
        fetch_capped_with_status("HTTP/1.1 200 OK", body, extra, cap).await
    }

    /// [`fetch_capped`] answering with the given status line.
    async fn fetch_capped_with_status(
        status_line: &'static str,
        body: Vec<u8>,
        extra: &[(&str, &str)],
        cap: usize,
    ) -> SafeFetchResponse {
        let mut headers = vec![("Content-Type".to_string(), "text/plain".to_string())];
        headers.extend(
            extra
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string())),
        );
        let (base_url, server) = spawn_test_server(1, move |_| TestResponse {
            status_line,
            headers: headers.clone(),
            body: body.clone(),
        })
        .await;
        let options = SafeRequestOptions {
            config: SafeFetchConfig {
                max_body_size: cap,
                ..SafeFetchConfig::default()
            },
            ..SafeRequestOptions::default()
        };
        let response = AcceleratedClient::new_http1_only()
            .unwrap()
            .request_safe_with_validators(
                &format!("{base_url}/body"),
                options,
                loopback_url_allowed_for_tests,
                loopback_redirect_allowed_for_tests,
            )
            .await
            .unwrap();
        server.await.unwrap();
        response
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[tokio::test]
    async fn a_body_that_ends_exactly_at_the_cap_is_not_truncated() {
        let response = fetch_capped(b"0123456789".to_vec(), &[], 10).await;
        assert_eq!(response.body.len(), 10);
        assert!(!response.truncated);
        assert!(response.cap_note().is_none());
    }

    #[tokio::test]
    async fn a_body_past_the_cap_is_cut_and_flagged() {
        let response = fetch_capped(b"0123456789ABCDEF".to_vec(), &[], 10).await;
        assert_eq!(&response.body[..], b"0123456789");
        assert!(response.truncated);
        assert!(response.cap_note().unwrap().contains("TRUNCATED"));
    }

    #[tokio::test]
    async fn a_compressed_body_is_judged_by_its_decoded_size() {
        let text = vec![b'a'; 4096];
        let wire = gzip(&text);
        assert!(wire.len() < 200, "test needs a small encoded body");

        // Decoded size exceeds the cap although Content-Length (encoded) is
        // far below it: still truncated.
        let cut = fetch_capped(wire.clone(), &[("Content-Encoding", "gzip")], 200).await;
        assert_eq!(cut.body.len(), 200);
        assert!(cut.truncated);

        // Decoded size equals the cap: whole body, not truncated.
        let exact = fetch_capped(wire, &[("Content-Encoding", "gzip")], 4096).await;
        assert_eq!(exact.body.len(), 4096);
        assert!(!exact.truncated);
    }

    #[tokio::test]
    async fn a_decoded_206_is_not_proven_whole_by_its_decoded_length() {
        // Content-Range counts encoded bytes; this one names the decoded
        // length, which a decoded-length comparison would wrongly accept.
        let wire = gzip(&[b'a'; 4096]);
        let response = fetch_capped_with_status(
            "HTTP/1.1 206 Partial Content",
            wire,
            &[
                ("Content-Encoding", "gzip"),
                ("Content-Range", "bytes 0-4095/4096"),
            ],
            DEFAULT_MAX_BODY_SIZE,
        )
        .await;
        assert_eq!(response.body.len(), 4096);
        let note = response.cap_note();
        // No offsets from the decoded length: the range cannot be verified.
        assert!(
            note.as_deref()
                .is_some_and(|n| n.contains("PARTIAL") && n.contains("cannot be verified")),
            "{note:?}"
        );
        assert!(!note.unwrap().contains("4095"));
    }

    #[tokio::test]
    async fn duplicate_range_and_length_headers_survive_ingestion() {
        // Two identical Content-Length lines are legal on the wire; both
        // must reach the single-header rule, as must both Content-Ranges.
        let response = fetch_capped_with_status(
            "HTTP/1.1 206 Partial Content",
            b"0123456789".to_vec(),
            &[
                ("Content-Length", "10"),
                ("Content-Length", "10"),
                ("Content-Range", "bytes 0-9/10"),
                ("Content-Range", "bytes 0-9/10"),
            ],
            DEFAULT_MAX_BODY_SIZE,
        )
        .await;
        let count = |name: &str| {
            response
                .headers
                .iter()
                .filter(|(n, _)| n.eq_ignore_ascii_case(name))
                .count()
        };
        assert_eq!(count("content-range"), 2);
        assert_eq!(count("content-length"), 2);
        let note = response.cap_note();
        assert!(
            note.as_deref()
                .is_some_and(|n| n.contains("cannot be verified")),
            "{note:?}"
        );
    }

    #[tokio::test]
    async fn an_undecoded_206_covering_the_whole_body_is_whole() {
        let response = fetch_capped_with_status(
            "HTTP/1.1 206 Partial Content",
            b"0123456789".to_vec(),
            &[("Content-Range", "bytes 0-9/10")],
            DEFAULT_MAX_BODY_SIZE,
        )
        .await;
        assert_eq!(response.cap_note(), None);
    }
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    use crate::error::NabError;
    use crate::fingerprint::chrome_profile;

    #[test]
    fn r2_a_session_pins_every_request_no_proxy_carries() {
        use hyper_util::client::proxy::matcher::Matcher;

        let addr = SocketAddr::from(([203, 0, 113, 7], 443));
        let session_post = |routing: Matcher| {
            let mut guard = SsrfGuard::new(SsrfPolicy::deny_all(), &Route::Environment);
            guard.names = NameCheck::Environment(Arc::new(routing));
            let mut hop = HopGuard::from_guard(&guard);
            hop.approve_override = Some(Arc::new(move |_: &Url, _: Option<&PreLookup>| Ok(addr)));
            SecretPost {
                build: Arc::new(|_: &Url, _: Option<SocketAddr>| bail!("not built in this test")),
                guard: Some(hop),
            }
        };
        let proxy = "http://proxy.example:3128";
        let site = "https://site.example/login";
        // (proxy settings, URL, pinned): a request a proxy carries is
        // approved but not pinned; every direct one is pinned.
        let cases = [
            (Matcher::builder().build(), site, true),
            (Matcher::builder().all(proxy).build(), site, false),
            (
                Matcher::builder().all(proxy).no("site.example").build(),
                site,
                true,
            ),
            (
                Matcher::builder().all(proxy).no(".site.example").build(),
                "https://www.site.example/login",
                true,
            ),
            (
                Matcher::builder().all(proxy).no("other.example").build(),
                site,
                false,
            ),
            (Matcher::builder().http(proxy).build(), site, true),
            (
                Matcher::builder().http(proxy).build(),
                "http://site.example/login",
                false,
            ),
        ];
        for (routing, url, pinned) in cases {
            let post = session_post(routing);
            let url = Url::parse(url).unwrap();
            let approved = post.approve_with(&url, None).unwrap();
            assert_eq!(approved.is_some(), pinned, "{url}");
        }
    }

    #[test]
    fn a_session_login_hop_to_a_private_address_follows_the_policy_it_is_given() {
        // What NAB_SSRF_ALLOW_PRIVATE does for `nab fetch`, a policy that
        // allows private addresses does for a login hop; loopback stays out.
        let entry = crate::session::build_transient_entry(None, None).unwrap();
        let hop = |policy: SsrfPolicy, url: &str| {
            let client = AcceleratedClient::from_session_with_policy(&entry, policy).unwrap();
            let post = client.secret_post_client().unwrap();
            post.approve_with(&Url::parse(url).unwrap(), None)
        };
        let relaxed = || SsrfPolicy::deny_all().with_allow_private(true);
        assert!(hop(SsrfPolicy::deny_all(), "http://10.0.0.5/login").is_err());
        assert!(hop(relaxed(), "http://10.0.0.5/login").is_ok());
        assert!(hop(relaxed(), "http://127.0.0.1/login").is_err());
    }

    #[derive(Debug)]
    struct TestResponse {
        status_line: &'static str,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl TestResponse {
        fn ok(body: impl Into<Vec<u8>>, content_type: &str) -> Self {
            Self {
                status_line: "HTTP/1.1 200 OK",
                headers: vec![("Content-Type".to_string(), content_type.to_string())],
                body: body.into(),
            }
        }

        fn redirect(location: &str) -> Self {
            Self {
                status_line: "HTTP/1.1 302 Found",
                headers: vec![("Location".to_string(), location.to_string())],
                body: Vec::new(),
            }
        }

        fn redirect_setting_cookie(location: &str, cookie: &str) -> Self {
            let mut response = Self::redirect(location);
            response
                .headers
                .push(("Set-Cookie".to_string(), cookie.to_string()));
            response
        }

        fn into_bytes(self) -> Vec<u8> {
            use std::fmt::Write;
            let mut response = format!("{}\r\n", self.status_line);
            let mut has_content_length = false;

            for (name, value) in &self.headers {
                if name.eq_ignore_ascii_case("content-length") {
                    has_content_length = true;
                }
                let _ = write!(response, "{name}: {value}\r\n");
            }

            if !has_content_length {
                let _ = write!(response, "Content-Length: {}\r\n", self.body.len());
            }
            response.push_str("Connection: close\r\n\r\n");

            let mut bytes = response.into_bytes();
            bytes.extend(self.body);
            bytes
        }
    }

    async fn spawn_test_server<F>(expected_requests: usize, handler: F) -> (String, JoinHandle<()>)
    where
        F: Fn(String) -> TestResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local test server");
        let address = listener
            .local_addr()
            .expect("read local test server address");
        let handler = Arc::new(handler);

        let server = tokio::spawn(async move {
            for _ in 0..expected_requests {
                let (mut stream, _) = listener.accept().await.expect("accept test connection");
                let mut request = Vec::new();
                let mut buffer = [0_u8; 1024];

                loop {
                    let read = stream.read(&mut buffer).await.expect("read request");
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }

                let response = handler(String::from_utf8_lossy(&request).into_owned());
                stream
                    .write_all(&response.into_bytes())
                    .await
                    .expect("write response");
            }
        });

        (format!("http://{address}"), server)
    }

    // ─── MIK-11358: guarded clients ──────────────────────────────────────

    /// A lookup that knows one name, so a test controls where it resolves.
    fn lookup_to(name: &'static str, addr: SocketAddr) -> GuardLookup {
        Arc::new(
            move |host: &str| {
                if host == name { vec![addr] } else { Vec::new() }
            },
        )
    }

    /// A listener standing in for a protected target: a guarded client must
    /// never reach it.
    async fn protected_target() -> (TcpListener, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind protected target");
        let addr = listener.local_addr().expect("protected target address");
        (listener, addr)
    }

    async fn saw_no_connection(listener: &TcpListener) -> bool {
        tokio::time::timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err()
    }

    fn error_chain(error: &dyn std::error::Error) -> String {
        let mut text = error.to_string();
        let mut source = error.source();
        while let Some(cause) = source {
            text.push_str(": ");
            text.push_str(&cause.to_string());
            source = cause.source();
        }
        text
    }

    #[tokio::test]
    async fn a_guarded_client_refuses_a_name_that_resolves_to_loopback() {
        let (target, addr) = protected_target().await;
        let client = AcceleratedClient::new_guarded_for_test(
            SsrfPolicy::deny_all(),
            Redirects::Follow,
            lookup_to("blocked.test", addr),
            Vec::new(),
        )
        .expect("guarded client");

        let error = client
            .inner()
            .get(format!("http://blocked.test:{}/", addr.port()))
            .send()
            .await
            .expect_err("the name resolves to loopback: refused");

        assert!(
            error_chain(&error).contains("denied"),
            "not an SSRF refusal: {}",
            error_chain(&error)
        );
        assert!(saw_no_connection(&target).await, "the target was reached");
    }

    #[tokio::test]
    async fn a_guarded_client_connects_to_an_answer_the_fixture_admits() {
        let (base, server) =
            spawn_test_server(1, |_| TestResponse::ok("hello", "text/plain")).await;
        let addr: SocketAddr = base.trim_start_matches("http://").parse().expect("addr");
        let client = AcceleratedClient::new_guarded_for_test(
            SsrfPolicy::deny_all(),
            Redirects::Follow,
            lookup_to("fixture.test", addr),
            vec![addr],
        )
        .expect("guarded client");

        let body = client
            .inner()
            .get(format!("http://fixture.test:{}/", addr.port()))
            .send()
            .await
            .expect("admitted answer connects")
            .text()
            .await
            .expect("body");

        assert_eq!(body, "hello");
        server.abort();
    }

    // ─── MIK-11485: a guarded client's redirect limit is the one it states ────

    /// A server whose `/rK` redirects to `/r(K+1)` while K is below
    /// `redirects`, and answers 200 at `/r{redirects}`. A test aborts the
    /// server when done, so a run that stops early cannot hang on it.
    async fn redirect_chain(redirects: usize) -> (SocketAddr, JoinHandle<()>) {
        let (base, server) = spawn_test_server(redirects + 2, move |request| {
            let step = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|path| path.strip_prefix("/r"))
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(0);
            if step < redirects {
                TestResponse::redirect(&format!("/r{}", step + 1))
            } else {
                TestResponse::ok("end", "text/plain")
            }
        })
        .await;
        let addr = base.trim_start_matches("http://").parse().expect("addr");
        (addr, server)
    }

    /// A guarded client that follows redirects, with `chain.test` standing
    /// for the fixture.
    fn follow_client_for(addr: SocketAddr) -> AcceleratedClient {
        AcceleratedClient::new_guarded_for_test(
            SsrfPolicy::deny_all(),
            Redirects::Follow,
            lookup_to("chain.test", addr),
            vec![addr],
        )
        .expect("guarded client")
    }

    /// The main client of a guarded client follows up to ten redirects, as
    /// `Policy::limited(10)` does. RED before: it refused the tenth.
    #[tokio::test]
    async fn a_guarded_client_follows_ten_redirects() {
        let (addr, server) = redirect_chain(10).await;
        let client = follow_client_for(addr);
        let response = client
            .inner()
            .get(format!("http://chain.test:{}/r0", addr.port()))
            .send()
            .await
            .expect("ten redirects are within a limit of ten");
        assert_eq!(response.text().await.expect("body"), "end");
        server.abort();
    }

    /// The eleventh redirect is refused. GUARD: before and after the fix.
    #[tokio::test]
    async fn a_guarded_client_refuses_an_eleventh_redirect() {
        let (addr, server) = redirect_chain(11).await;
        let client = follow_client_for(addr);
        let error = client
            .inner()
            .get(format!("http://chain.test:{}/r0", addr.port()))
            .send()
            .await
            .expect_err("eleven redirects are over a limit of ten");
        assert!(error.is_redirect(), "{error}");
        assert!(
            error_chain(&error).contains("too many redirects"),
            "not the redirect limit: {}",
            error_chain(&error)
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_guarded_client_refuses_a_redirect_to_a_loopback_literal() {
        let (target, target_addr) = protected_target().await;
        let location = format!("http://{target_addr}/");
        let (base, server) = spawn_test_server(1, move |_| TestResponse::redirect(&location)).await;
        let addr: SocketAddr = base.trim_start_matches("http://").parse().expect("addr");
        let client = AcceleratedClient::new_guarded_for_test(
            SsrfPolicy::deny_all(),
            Redirects::Follow,
            lookup_to("hop.test", addr),
            vec![addr],
        )
        .expect("guarded client");

        let error = client
            .inner()
            .get(format!("http://hop.test:{}/", addr.port()))
            .send()
            .await
            .expect_err("the hop targets loopback: refused");

        assert!(
            error_chain(&error).contains("denied"),
            "not an SSRF refusal: {}",
            error_chain(&error)
        );
        assert!(saw_no_connection(&target).await, "the target was reached");
        server.abort();
    }

    #[tokio::test]
    async fn a_guarded_client_refuses_a_redirect_to_a_name_that_resolves_to_loopback() {
        let (target, target_addr) = protected_target().await;
        let location = format!("http://inner.test:{}/", target_addr.port());
        let (base, server) = spawn_test_server(1, move |_| TestResponse::redirect(&location)).await;
        let addr: SocketAddr = base.trim_start_matches("http://").parse().expect("addr");
        let lookup: GuardLookup = Arc::new(move |host: &str| match host {
            "hop.test" => vec![addr],
            "inner.test" => vec![target_addr],
            _ => Vec::new(),
        });
        let client = AcceleratedClient::new_guarded_for_test(
            SsrfPolicy::deny_all(),
            Redirects::Follow,
            lookup,
            vec![addr],
        )
        .expect("guarded client");

        let error = client
            .inner()
            .get(format!("http://hop.test:{}/", addr.port()))
            .send()
            .await
            .expect_err("the hop's name resolves to loopback: refused");

        assert!(
            error_chain(&error).contains("denied"),
            "not an SSRF refusal: {}",
            error_chain(&error)
        );
        assert!(saw_no_connection(&target).await, "the target was reached");
        server.abort();
    }

    #[test]
    fn the_environment_route_resolves_here_only_what_a_proxy_carries() {
        use hyper_util::client::proxy::matcher::Matcher;
        let check = NameCheck::Environment(Arc::new(
            Matcher::builder()
                .all("http://proxy.example:3128")
                .no("direct.example")
                .build(),
        ));
        let carried = Url::parse("http://far.example/").unwrap();
        let no_proxy = Url::parse("http://direct.example/").unwrap();
        // A proxy resolves the carried name: checked here. A NO_PROXY host
        // goes direct: the client's resolver vets it.
        assert!(check.resolves_here(&carried));
        assert!(!check.resolves_here(&no_proxy));
        assert!(NameCheck::ResolveHere.resolves_here(&no_proxy));
        assert!(!NameCheck::Resolver.resolves_here(&carried));
        assert!(!NameCheck::LiteralsOnly.resolves_here(&carried));
        assert!(check.resolver_applies() && NameCheck::Resolver.resolver_applies());
        assert!(!NameCheck::ResolveHere.resolver_applies());
        assert!(!NameCheck::LiteralsOnly.resolver_applies());
    }

    // ─── Resolver decisions ──────────────────────────────────────────────

    async fn resolve_answers(
        policy: SsrfPolicy,
        exempt: &[&str],
        answers: Vec<SocketAddr>,
    ) -> std::result::Result<Vec<SocketAddr>, String> {
        use reqwest::dns::Resolve;
        let lookup: GuardLookup = Arc::new(move |_| answers.clone());
        let resolver = SsrfResolver {
            policy,
            exempt: exempt.iter().map(|host| (*host).to_owned()).collect(),
            lookup: Some(lookup),
            admit: Vec::new(),
        };
        match resolver.resolve("x.test".parse().expect("a name")).await {
            Ok(found) => Ok(found.collect()),
            Err(error) => Err(error.to_string()),
        }
    }

    fn sock(text: &str) -> SocketAddr {
        text.parse().expect("socket address")
    }

    #[tokio::test]
    async fn the_resolver_refuses_a_name_with_any_denied_answer() {
        let public = sock("93.184.216.34:0");
        assert_eq!(
            resolve_answers(SsrfPolicy::deny_all(), &[], vec![public]).await,
            Ok(vec![public])
        );
        for denied in ["127.0.0.1:0", "10.0.0.5:0", "169.254.169.254:0"] {
            let refused = resolve_answers(SsrfPolicy::deny_all(), &[], vec![public, sock(denied)])
                .await
                .expect_err("one denied answer refuses the whole name");
            assert!(refused.contains("denied"), "{denied}: {refused}");
        }
    }

    #[tokio::test]
    async fn the_resolver_judges_an_ipv4_mapped_address_by_its_ipv4_form() {
        let denied = resolve_answers(
            SsrfPolicy::deny_all(),
            &[],
            vec![sock("[::ffff:127.0.0.1]:0")],
        )
        .await;
        assert!(denied.is_err(), "{denied:?}");
        let permitted = sock("[::ffff:93.184.216.34]:0");
        assert_eq!(
            resolve_answers(SsrfPolicy::deny_all(), &[], vec![permitted]).await,
            Ok(vec![permitted])
        );
    }

    #[tokio::test]
    async fn the_resolver_refuses_a_name_with_no_answers() {
        assert!(
            resolve_answers(SsrfPolicy::deny_all(), &[], Vec::new())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn the_opt_out_admits_private_answers_but_never_loopback() {
        let private = sock("10.0.0.5:0");
        let relaxed = SsrfPolicy::deny_all().with_allow_private(true);
        assert_eq!(
            resolve_answers(relaxed.clone(), &[], vec![private]).await,
            Ok(vec![private])
        );
        assert!(
            resolve_answers(relaxed.clone(), &[], vec![sock("127.0.0.1:0")])
                .await
                .is_err()
        );
        assert!(
            resolve_answers(relaxed, &[], vec![sock("169.254.169.254:0")])
                .await
                .is_err()
        );
        let listed = SsrfPolicy::deny_all().with_allowlist_entries(["10.0.0.0/8"].iter());
        assert_eq!(
            resolve_answers(listed, &[], vec![private]).await,
            Ok(vec![private])
        );
    }

    #[tokio::test]
    async fn the_environments_proxy_host_is_resolved_without_the_policy() {
        let private = sock("10.0.0.5:0");
        assert!(
            resolve_answers(SsrfPolicy::deny_all(), &[], vec![private])
                .await
                .is_err()
        );
        assert_eq!(
            resolve_answers(SsrfPolicy::deny_all(), &["X.TEST"], vec![private]).await,
            Ok(vec![private])
        );
    }

    #[tokio::test]
    async fn a_guarded_client_sends_a_cookie_the_page_set_on_the_next_request() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_in_server = Arc::clone(&seen);
        let (base, server) = spawn_test_server(2, move |request| {
            seen_in_server.lock().unwrap().push(request.clone());
            let mut response = TestResponse::ok("ok", "text/plain");
            if request.starts_with("GET /form ") {
                response
                    .headers
                    .push(("Set-Cookie".to_string(), "s=1; Path=/".to_string()));
            }
            response
        })
        .await;
        let addr: SocketAddr = base.trim_start_matches("http://").parse().expect("addr");
        let client = AcceleratedClient::new_guarded_for_test(
            SsrfPolicy::deny_all(),
            Redirects::Follow,
            lookup_to("cookie.test", addr),
            vec![addr],
        )
        .expect("guarded client");

        let port = addr.port();
        client
            .inner()
            .get(format!("http://cookie.test:{port}/form"))
            .send()
            .await
            .expect("form page");
        client
            .inner()
            .post(format!("http://cookie.test:{port}/submit"))
            .body("a=b")
            .send()
            .await
            .expect("submit");

        let requests = seen.lock().unwrap().clone();
        assert!(
            requests[1].to_ascii_lowercase().contains("cookie: s=1"),
            "the cookie was not carried: {}",
            requests[1]
        );
        server.await.unwrap();
    }

    // ─── Existing tests ──────────────────────────────────────────────────

    #[tokio::test]
    async fn test_fetch_example() {
        let (base_url, server) = spawn_test_server(1, |request| {
            assert!(
                request.starts_with("GET /example HTTP/1.1\r\n"),
                "unexpected request: {request}"
            );
            TestResponse::ok("stable test body", "text/plain")
        })
        .await;

        let client = AcceleratedClient::from_client(
            crate::tls::reqwest_builder(crate::tls::Alpn::Http1)
                .http1_only()
                .brotli(true)
                .zstd(true)
                .gzip(true)
                .deflate(true)
                .build()
                .unwrap(),
        )
        .unwrap();
        let response = client.fetch(&format!("{base_url}/example")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), "stable test body");
        server.await.unwrap();
    }

    /// Whether an environment proxy carries `rebind.test` or the loopback
    /// first hop. A proxy resolves the host itself, so a pinning test cannot
    /// hold; it stands down, loudly.
    fn rebind_host_is_proxied() -> bool {
        let matcher = hyper_util::client::proxy::matcher::Matcher::from_system();
        let carried = ["http://rebind.test/", "http://127.0.0.1/"]
            .iter()
            .any(|url| {
                matcher
                    .intercept(&url.parse::<http::Uri>().unwrap())
                    .is_some()
            });
        if carried {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "SKIPPED mik11286 test: a proxy from the environment (HTTP_PROXY, ALL_PROXY) carries rebind.test or 127.0.0.1"
            );
        }
        carried
    }

    /// A 3xx that is not a followed redirect is the answer: a 304 with a
    /// Location, and a 302 with none, each end after one request.
    #[tokio::test]
    async fn mik11286_a_terminal_3xx_is_returned_not_followed() {
        for (status_line, location) in [
            ("HTTP/1.1 304 Not Modified", Some("/elsewhere")),
            ("HTTP/1.1 302 Found", None),
        ] {
            let (base_url, server) = spawn_test_server(1, move |_| TestResponse {
                status_line,
                headers: location
                    .map(|l| vec![("Location".to_string(), l.to_string())])
                    .unwrap_or_default(),
                body: Vec::new(),
            })
            .await;
            let response = AcceleratedClient::new_http1_only()
                .unwrap()
                .request_safe_with_validators(
                    &format!("{base_url}/x"),
                    SafeRequestOptions::default(),
                    loopback_url_allowed_for_tests,
                    loopback_redirect_allowed_for_tests,
                )
                .await
                .expect("a terminal 3xx is returned");
            assert_eq!(
                response.status.as_u16(),
                status_line[9..12].parse::<u16>().unwrap()
            );
            assert_eq!(response.redirect_count, 0);
            server.await.unwrap();
        }
    }

    /// MIK-11286: the first host is a name nothing resolves, pinned by the
    /// validator; a cookie a hop sets reaches the next hop and a later call.
    #[tokio::test]
    async fn mik11286_a_session_pins_a_first_host_and_keeps_a_hop_cookie() {
        if rebind_host_is_proxied() {
            return;
        }
        let (server_url, server) = spawn_test_server(3, |request| {
            if request.starts_with("GET /start ") {
                TestResponse::redirect_setting_cookie("/next", "k=1; Path=/")
            } else {
                assert!(request.contains("k=1"), "cookie missing: {request}");
                TestResponse::ok("done", "text/plain")
            }
        })
        .await;
        let approved: SocketAddr = server_url
            .trim_start_matches("http://")
            .parse()
            .expect("server address");
        let base = format!("http://rebind.test:{}", approved.port());
        let entry = crate::session::build_transient_entry(None, Some(&base)).unwrap();
        let client = AcceleratedClient::from_session(&entry).unwrap();
        let pin = move |url: &Url| match url.host_str() {
            Some("rebind.test") => Ok(approved),
            _ => loopback_redirect_allowed_for_tests(url),
        };

        let first = client
            .request_safe_with_validators(
                &format!("{base}/start"),
                SafeRequestOptions::default(),
                pin,
                pin,
            )
            .await
            .expect("the pinned first host and hop are reached");
        assert_eq!(first.text_lossy(), "done");
        let second = client
            .request_safe_with_validators(
                &format!("{base}/again"),
                SafeRequestOptions::default(),
                pin,
                pin,
            )
            .await
            .expect("the later call is reached");
        assert_eq!(second.text_lossy(), "done");
        server.await.unwrap();
    }

    /// MIK-11286: a session request connects each redirect hop to the
    /// address the SSRF check approved, never to a fresh DNS answer, and
    /// keeps the session's cookies. `rebind.test` has no DNS answer of its
    /// own, so only a connection pinned to the approved address reaches it.
    #[tokio::test]
    async fn mik11286_a_session_redirect_hop_connects_to_the_approved_address() {
        if rebind_host_is_proxied() {
            return;
        }
        let (target_url, target) = spawn_test_server(1, |request| {
            assert!(request.starts_with("GET /next "), "{request}");
            assert!(
                request.contains("sid=1"),
                "session cookie missing: {request}"
            );
            TestResponse::ok("pinned", "text/plain")
        })
        .await;
        let approved: SocketAddr = target_url
            .trim_start_matches("http://")
            .parse()
            .expect("target address");
        let hop = format!("http://rebind.test:{}/next", approved.port());
        let (start_url, start) = spawn_test_server(1, {
            let hop = hop.clone();
            move |_| TestResponse::redirect(&hop)
        })
        .await;
        let entry = crate::session::build_transient_entry(Some("sid=1"), Some(&hop)).unwrap();
        let client = AcceleratedClient::from_session(&entry).unwrap();

        let response = client
            .request_safe_with_validators(
                &format!("{start_url}/start"),
                SafeRequestOptions::default(),
                loopback_url_allowed_for_tests,
                move |url: &Url| match url.host_str() {
                    Some("rebind.test") => Ok(approved),
                    _ => loopback_redirect_allowed_for_tests(url),
                },
            )
            .await
            .expect("the pinned hop is reached");

        assert_eq!(response.text_lossy(), "pinned");
        start.await.unwrap();
        target.await.unwrap();
    }

    #[tokio::test]
    async fn test_fetch_example_http1_only() {
        let (base_url, server) = spawn_test_server(1, |request| {
            assert!(
                request.starts_with("GET /example HTTP/1.1\r\n"),
                "unexpected request: {request}"
            );
            TestResponse::ok("stable test body", "text/plain")
        })
        .await;

        let client = AcceleratedClient::new_http1_only().unwrap();
        let response = client.fetch(&format!("{base_url}/example")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.version(), reqwest::Version::HTTP_11);
        assert_eq!(response.text().await.unwrap(), "stable test body");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn test_compression_negotiation() {
        let (base_url, server) = spawn_test_server(1, |request| {
            let request_lower = request.to_ascii_lowercase();
            let accept_encoding = request_lower
                .lines()
                .find(|line| line.starts_with("accept-encoding:"))
                .expect("request should include accept-encoding header");
            for encoding in ["gzip", "br", "zstd", "deflate"] {
                assert!(
                    accept_encoding.contains(encoding),
                    "accept-encoding header should advertise {encoding}: {accept_encoding}"
                );
            }
            TestResponse::ok("compression negotiated", "text/plain")
        })
        .await;

        let client = AcceleratedClient::from_client(
            crate::tls::reqwest_builder(crate::tls::Alpn::Http1)
                .http1_only()
                .brotli(true)
                .zstd(true)
                .gzip(true)
                .deflate(true)
                .build()
                .unwrap(),
        )
        .unwrap();
        let response = client
            .fetch(&format!("{base_url}/compression"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), "compression negotiated");
        server.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires external network access"]
    async fn test_fetch_example_live() {
        let client = AcceleratedClient::new().unwrap();
        let response = client.fetch("https://httpbin.org/get").await.unwrap();
        assert!(response.status().is_success());
    }

    #[tokio::test]
    #[ignore = "requires external network access"]
    async fn test_compression_negotiation_live() {
        let client = AcceleratedClient::new().unwrap();
        let response = client.fetch("https://httpbin.org/brotli").await.unwrap();
        assert!(response.status().is_success());
    }

    // ─── SafeFetchConfig ─────────────────────────────────────────────────

    #[test]
    fn safe_fetch_config_defaults() {
        let config = SafeFetchConfig::default();
        assert_eq!(config.max_redirects, DEFAULT_MAX_REDIRECTS);
        assert_eq!(config.max_body_size, DEFAULT_MAX_BODY_SIZE);
        assert!(config.prefer_markdown);
    }

    #[test]
    fn safe_fetch_config_custom() {
        let config = SafeFetchConfig {
            max_redirects: 3,
            max_body_size: 1024,
            prefer_markdown: false,
        };
        assert_eq!(config.max_redirects, 3);
        assert_eq!(config.max_body_size, 1024);
        assert!(!config.prefer_markdown);
    }

    // ─── SafeFetchResponse ───────────────────────────────────────────────

    #[test]
    fn safe_fetch_response_text_lossy() {
        let resp = SafeFetchResponse {
            status: StatusCode::OK,
            version: reqwest::Version::HTTP_11,
            url: Url::parse("https://example.com").unwrap(),
            content_type: "text/html".to_string(),
            headers: vec![],
            body: Bytes::from("Hello world"),
            truncated: false,
            redirect_count: 0,
        };
        assert_eq!(resp.text_lossy(), "Hello world");
    }

    #[test]
    fn safe_fetch_response_text_lossy_non_utf8() {
        let resp = SafeFetchResponse {
            status: StatusCode::OK,
            version: reqwest::Version::HTTP_11,
            url: Url::parse("https://example.com").unwrap(),
            content_type: "text/html".to_string(),
            headers: vec![],
            body: Bytes::from_static(&[0xff, b'H', b'i']),
            truncated: false,
            redirect_count: 0,
        };
        let text = resp.text_lossy();
        assert!(text.contains("Hi"));
    }

    /// MIK-11453 CHS.1: the client helper decodes by the header's charset.
    #[test]
    fn safe_fetch_response_text_follows_the_header_charset() {
        let resp = SafeFetchResponse {
            status: StatusCode::OK,
            version: reqwest::Version::HTTP_11,
            url: Url::parse("https://example.com").unwrap(),
            content_type: "text/html; charset=windows-1252".to_string(),
            headers: vec![],
            body: Bytes::from_static(b"caf\xE9 \x93x\x94"),
            truncated: false,
            redirect_count: 0,
        };
        assert_eq!(resp.text_lossy(), "café \u{201c}x\u{201d}");
    }

    #[test]
    fn safe_fetch_response_is_markdown_true() {
        let resp = SafeFetchResponse {
            status: StatusCode::OK,
            version: reqwest::Version::HTTP_11,
            url: Url::parse("https://example.com").unwrap(),
            content_type: "text/markdown".to_string(),
            headers: vec![],
            body: Bytes::from("# Hello"),
            truncated: false,
            redirect_count: 0,
        };
        assert!(resp.is_markdown());
    }

    #[test]
    fn safe_fetch_response_is_markdown_with_charset() {
        let resp = SafeFetchResponse {
            status: StatusCode::OK,
            version: reqwest::Version::HTTP_11,
            url: Url::parse("https://example.com").unwrap(),
            content_type: "text/markdown; charset=utf-8".to_string(),
            headers: vec![],
            body: Bytes::from("# Hello"),
            truncated: false,
            redirect_count: 0,
        };
        assert!(resp.is_markdown());
    }

    #[test]
    fn safe_fetch_response_is_markdown_false_for_html() {
        let resp = SafeFetchResponse {
            status: StatusCode::OK,
            version: reqwest::Version::HTTP_11,
            url: Url::parse("https://example.com").unwrap(),
            content_type: "text/html".to_string(),
            headers: vec![],
            body: Bytes::from("<h1>Hello</h1>"),
            truncated: false,
            redirect_count: 0,
        };
        assert!(!resp.is_markdown());
    }

    // ─── Client constructors ─────────────────────────────────────────────

    #[test]
    fn client_new_succeeds() {
        assert!(AcceleratedClient::new().is_ok());
    }

    #[test]
    fn client_new_no_redirect_succeeds() {
        assert!(AcceleratedClient::new_no_redirect().is_ok());
    }

    #[test]
    fn round468_supplied_https_cookies_never_go_over_plain_http() {
        let client = AcceleratedClient::new().unwrap();
        let login: Url = "https://a.example/login".parse().unwrap();
        assert!(client.add_cookies("sid=1", &login));
        let jar = client.cookies.as_ref().unwrap();
        let sent = |u: &str| jar.cookies(&u.parse().unwrap()).is_some();
        assert!(sent("https://a.example/session"));
        assert!(!sent("http://a.example/session"));
        assert!(!sent("https://sub.a.example/session"));
    }

    #[tokio::test]
    async fn from_client_with_profile_builds_a_twin_with_the_stored_profile_headers() {
        let profile = chrome_profile();
        let expected_user_agent = profile.user_agent.to_ascii_lowercase();
        let expected_accept_language = profile.accept_language.to_ascii_lowercase();
        let (base_url, server) = spawn_test_server(1, move |request| {
            let request = request.to_ascii_lowercase();
            assert!(
                request.contains(&format!("user-agent: {expected_user_agent}\r\n")),
                "request should include stored profile user-agent: {request}"
            );
            assert!(
                request.contains(&format!("accept-language: {expected_accept_language}\r\n")),
                "request should include stored profile accept-language: {request}"
            );
            TestResponse::ok("profile headers stable", "text/plain")
        })
        .await;

        let client = AcceleratedClient::from_client_with_profile(
            crate::tls::reqwest_builder(crate::tls::Alpn::Http1)
                .http1_only()
                .brotli(true)
                .zstd(true)
                .gzip(true)
                .deflate(true)
                .build()
                .unwrap(),
            profile,
            None,
            SecretTwin::Opaque,
            None,
        )
        .unwrap();

        // The checked path is refused on a client made by `from_client` (it
        // holds one supplied client nab cannot route for); this test keeps
        // what it was written to hold: the twin that `from_client_with_profile`
        // builds carries the stored profile's headers.
        let response = client
            .no_redirect_client
            .get(format!("{base_url}/profile"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), "profile headers stable");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rotate_profile_returns_error_and_preserves_profile_truth() {
        let profile = chrome_profile();
        let expected_user_agent = profile.user_agent.to_ascii_lowercase();
        let expected_accept_language = profile.accept_language.to_ascii_lowercase();
        let (base_url, server) = spawn_test_server(1, move |request| {
            let request = request.to_ascii_lowercase();
            assert!(
                request.contains(&format!("user-agent: {expected_user_agent}\r\n")),
                "request should keep the original user-agent after failed rotation: {request}"
            );
            assert!(
                request.contains(&format!("accept-language: {expected_accept_language}\r\n")),
                "request should keep the original accept-language after failed rotation: {request}"
            );
            TestResponse::ok("rotation remains truthful", "text/plain")
        })
        .await;

        let client = AcceleratedClient::with_profile(profile.clone()).unwrap();
        let error = client.rotate_profile().await.unwrap_err().to_string();
        assert!(
            error.contains("create a new AcceleratedClient"),
            "rotation failure should explain the truthful recovery path: {error}"
        );

        let stored_profile = client.profile().await;
        assert_eq!(stored_profile.user_agent, profile.user_agent);
        assert_eq!(stored_profile.accept_language, profile.accept_language);

        let config = SafeFetchConfig::default();
        let response = client
            .request_safe_with_validators(
                &format!("{base_url}/rotate"),
                SafeRequestOptions {
                    config,
                    ..SafeRequestOptions::default()
                },
                loopback_url_allowed_for_tests,
                loopback_redirect_allowed_for_tests,
            )
            .await
            .unwrap();
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(response.text_lossy(), "rotation remains truthful");
        server.await.unwrap();
    }

    #[test]
    fn client_default_succeeds() {
        let _client = AcceleratedClient::default();
    }

    // ─── fetch_safe SSRF blocking ────────────────────────────────────────

    #[tokio::test]
    async fn fetch_safe_blocks_loopback() {
        let client = AcceleratedClient::new().unwrap();
        let config = SafeFetchConfig::default();
        let result = client.fetch_safe("http://127.0.0.1/secret", &config).await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("SSRF"), "Error should mention SSRF: {err}");
    }

    #[tokio::test]
    async fn fetch_safe_blocks_private_ip() {
        let client = AcceleratedClient::new().unwrap();
        let config = SafeFetchConfig::default();
        let result = client.fetch_safe("http://192.168.1.1/admin", &config).await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("SSRF"), "Error should mention SSRF: {err}");
    }

    #[tokio::test]
    async fn fetch_safe_blocks_mapped_ipv6() {
        let client = AcceleratedClient::new().unwrap();
        let config = SafeFetchConfig::default();
        let result = client
            .fetch_safe("http://[::ffff:127.0.0.1]/secret", &config)
            .await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("SSRF"), "Error should mention SSRF: {err}");
    }

    // ─── MIK-9896: the per-hop gate, typed errors, the body rule ─────────

    /// A gate that records each hop URL it is asked about and refuses every
    /// hop after the first `allow` ones.
    struct RecordingGate {
        seen: Mutex<Vec<String>>,
        allow: usize,
    }

    #[derive(Debug, thiserror::Error)]
    #[error("gate refused {0}")]
    struct Refused(String);

    impl RecordingGate {
        fn new(allow: usize) -> Self {
            Self {
                seen: Mutex::new(Vec::new()),
                allow,
            }
        }

        fn urls(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl HopGate for RecordingGate {
        fn admit<'a>(&'a self, url: &'a Url) -> futures::future::BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                let mut seen = self.seen.lock().unwrap();
                seen.push(url.to_string());
                if seen.len() > self.allow {
                    Err(anyhow::Error::new(Refused(url.to_string())))
                } else {
                    Ok(())
                }
            })
        }
    }

    async fn gated(
        url: &str,
        options: SafeRequestOptions,
        gate: &dyn HopGate,
        read_body: ReadBody,
    ) -> Result<SafeFetchResponse> {
        let client = AcceleratedClient::new().unwrap();
        tokio::time::timeout(
            Duration::from_secs(3),
            client.request_safe_gated(
                url,
                options,
                loopback_url_allowed_for_tests,
                loopback_redirect_allowed_for_tests,
                gate,
                read_body,
            ),
        )
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out after 3 s")))
    }

    /// A client nab built without a guard, on the proxy settings `source`
    /// (what `new()` builds, with a fixed snapshot in place of the environment).
    fn unguarded_client_on(source: ProxySnapshot) -> AcceleratedClient {
        let profile = random_profile();
        let spec = TransportSpec::new(profile.to_headers(), TransportMode::Http2Adaptive, source);
        let jar = new_jar();
        let client = spec
            .build(spec.follow(10), Some(Arc::clone(&jar)), None)
            .unwrap();
        let no_redirect_client = spec
            .build(reqwest::redirect::Policy::none(), None, None)
            .unwrap();
        let secret_twin = spec.secret_twin(&jar);
        AcceleratedClient::from_parts(
            client,
            no_redirect_client,
            profile,
            Some(spec),
            None,
            Some(jar),
            secret_twin,
        )
    }

    #[test]
    fn only_a_proxy_that_carries_a_name_spares_the_local_lookup() {
        use hyper_util::client::proxy::matcher::Matcher;
        let policy = SsrfPolicy::deny_all();
        let proxy = "http://proxy.example:3128";
        let env = |matcher: Matcher| -> ProxySnapshot { Some(Arc::new(matcher)) };
        let unresolvable = Url::parse("http://never-resolves-here.invalid/x").unwrap();
        let literal = Url::parse("http://127.0.0.1/").unwrap();
        let local = Url::parse("http://localhost/").unwrap();

        // (a) The proxy carries the name: no lookup is made here (a name nothing
        // resolves is not refused for that), and a literal is still checked.
        let carried = unguarded_client_on(env(Matcher::builder().all(proxy).build()));
        assert!(carried.validate_first_url(&unresolvable, &policy).is_ok());
        assert!(
            carried
                .validate_redirect_hop(&unresolvable, &policy)
                .is_ok()
        );
        assert!(carried.validate_first_url(&literal, &policy).is_err());

        // (b) No proxy, and (c) a proxy that does not carry the host (the
        // exclusion list: one host, a list, everything): the name is looked up
        // here and a private answer is refused.
        let lookups = [
            ("no proxy at all", None),
            ("an empty environment", env(Matcher::builder().build())),
            (
                "NO_PROXY names the host",
                env(Matcher::builder().all(proxy).no("localhost").build()),
            ),
            (
                "NO_PROXY is a list",
                env(Matcher::builder()
                    .all(proxy)
                    .no("other.test, localhost")
                    .build()),
            ),
            (
                "NO_PROXY is *",
                env(Matcher::builder().all(proxy).no("*").build()),
            ),
        ];
        for (what, source) in lookups {
            let client = unguarded_client_on(source);
            assert!(client.looks_names_up(&local), "{what}: no lookup");
            assert!(
                client.validate_first_url(&local, &policy).is_err(),
                "{what}: a private answer was not refused"
            );
            assert!(
                client.validate_redirect_hop(&local, &policy).is_err(),
                "{what}: a private redirect target was not refused"
            );
        }

        // The suffix form of the exclusion list, and the scheme split: a proxy
        // for https only does not carry an http URL, nor the reverse.
        let sub = Url::parse("http://a.suffix.test/").unwrap();
        let https_sub = Url::parse("https://a.suffix.test/").unwrap();
        let suffix = unguarded_client_on(env(Matcher::builder()
            .all(proxy)
            .no(".suffix.test")
            .build()));
        assert!(suffix.looks_names_up(&sub), "suffix exclusion");
        let tls_proxy = unguarded_client_on(env(Matcher::builder().https(proxy).build()));
        assert!(
            tls_proxy.looks_names_up(&sub),
            "an https proxy and an http URL"
        );
        assert!(!tls_proxy.looks_names_up(&https_sub));
        let clear_proxy = unguarded_client_on(env(Matcher::builder().http(proxy).build()));
        assert!(
            clear_proxy.looks_names_up(&https_sub),
            "an http proxy and an https URL"
        );
        assert!(!clear_proxy.looks_names_up(&sub));
    }

    #[test]
    fn a_tor_client_vets_a_name_without_resolving_it_here() {
        let policy = SsrfPolicy::deny_all();
        let client =
            AcceleratedClient::new_guarded(policy.clone(), Redirects::NoFollow, &Route::Tor)
                .unwrap();
        // Tor resolves names remotely: a name nothing here resolves is not
        // refused for that, and no lookup leaves this machine.
        let name = Url::parse("http://never-resolves-here.invalid/x").unwrap();
        assert!(client.validate_first_url(&name, &policy).is_ok());
        assert!(client.validate_redirect_hop(&name, &policy).is_ok());
        // A literal address is still checked.
        let literal = Url::parse("http://127.0.0.1/").unwrap();
        assert!(client.validate_first_url(&literal, &policy).is_err());
        assert!(client.validate_redirect_hop(&literal, &policy).is_err());
    }

    #[tokio::test]
    async fn request_safe_through_tor_is_not_refused_for_a_name_it_cannot_resolve_here() {
        // The path of `nab fetch --tor`: the name is Tor's to resolve, so the
        // request gets as far as the proxy (nothing listens there in the
        // test) and does not fail on a lookup made here.
        let policy = SsrfPolicy::deny_all();
        let client =
            AcceleratedClient::new_guarded(policy.clone(), Redirects::NoFollow, &Route::Tor)
                .unwrap();
        let sent = tokio::time::timeout(
            Duration::from_secs(20),
            client.request_safe(
                "http://never-resolves-here.invalid/",
                SafeRequestOptions {
                    ssrf_policy: policy,
                    ..SafeRequestOptions::default()
                },
            ),
        )
        .await
        .expect("the request timed out");
        if let Err(error) = sent {
            let text = format!("{error:#}");
            assert!(!text.contains("DNS resolution"), "{text}");
        }
    }

    #[tokio::test]
    async fn a_hop_gate_is_asked_about_each_hop_before_it_is_sent() {
        let (base, server) = spawn_test_server(2, |request| {
            if request.starts_with("GET /start ") {
                TestResponse::redirect("/final")
            } else {
                TestResponse::ok("done", "text/plain")
            }
        })
        .await;
        let gate = RecordingGate::new(usize::MAX);
        let response = gated(
            &format!("{base}/start"),
            SafeRequestOptions::default(),
            &gate,
            ReadBody::Always,
        )
        .await
        .unwrap();
        assert_eq!(response.text_lossy(), "done");
        assert_eq!(
            gate.urls(),
            vec![format!("{base}/start"), format!("{base}/final")]
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_hop_the_gate_refuses_is_never_requested_and_its_error_arrives_typed() {
        // One request expected: the refused hop must not be sent.
        let (base, server) = spawn_test_server(1, |_| TestResponse::redirect("/final")).await;
        let gate = RecordingGate::new(1);
        let error = gated(
            &format!("{base}/start"),
            SafeRequestOptions::default(),
            &gate,
            ReadBody::Always,
        )
        .await
        .unwrap_err();
        assert!(error.downcast_ref::<Refused>().is_some(), "{error:#}");
        assert_eq!(gate.urls().len(), 2);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_hop_that_ssrf_validation_refuses_never_reaches_the_gate() {
        let (base, server) = spawn_test_server(1, |_| TestResponse::redirect("/final")).await;
        let gate = RecordingGate::new(usize::MAX);
        let client = AcceleratedClient::new().unwrap();
        let result = client
            .request_safe_gated(
                &format!("{base}/start"),
                SafeRequestOptions::default(),
                loopback_url_allowed_for_tests,
                |_: &Url| Err(NabError::SsrfBlocked("no".into())),
                &gate,
                ReadBody::Always,
            )
            .await;
        assert!(result.is_err());
        assert_eq!(gate.urls(), vec![format!("{base}/start")]);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn too_many_redirects_is_a_typed_error() {
        let (base, server) = spawn_test_server(2, |request| {
            if request.starts_with("GET /a ") {
                TestResponse::redirect("/b")
            } else {
                TestResponse::redirect("/c")
            }
        })
        .await;
        let options = SafeRequestOptions {
            config: SafeFetchConfig {
                max_redirects: 1,
                ..SafeFetchConfig::default()
            },
            ..SafeRequestOptions::default()
        };
        let error = gated(
            &format!("{base}/a"),
            options,
            &RecordingGate::new(usize::MAX),
            ReadBody::Always,
        )
        .await
        .unwrap_err();
        assert!(
            error.downcast_ref::<TooManyRedirects>().is_some(),
            "{error:#}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn an_unreadable_location_is_a_typed_error() {
        let (base, server) = spawn_test_server(1, |_| TestResponse::redirect("http://")).await;
        let error = gated(
            &format!("{base}/a"),
            SafeRequestOptions::default(),
            &RecordingGate::new(usize::MAX),
            ReadBody::Always,
        )
        .await
        .unwrap_err();
        assert!(error.downcast_ref::<BadLocation>().is_some(), "{error:#}");
        server.await.unwrap();
    }

    /// The error of an unreadable `Location` holds none of the value: its
    /// message, its alternate form and its Debug form carry no credential.
    #[tokio::test]
    async fn an_unreadable_location_holds_no_credential() {
        let location = "http://user:pw@[::1/p?token=SECRET";
        let (base, server) = spawn_test_server(1, move |_| TestResponse::redirect(location)).await;
        let error = gated(
            &format!("{base}/a"),
            SafeRequestOptions::default(),
            &RecordingGate::new(usize::MAX),
            ReadBody::Always,
        )
        .await
        .unwrap_err();
        assert!(error.downcast_ref::<BadLocation>().is_some(), "{error:#}");
        for shown in [
            format!("{error}"),
            format!("{error:#}"),
            format!("{error:?}"),
        ] {
            assert!(
                !shown.contains("SECRET") && !shown.contains("pw@"),
                "{shown}"
            );
        }
        server.await.unwrap();
    }

    /// A server that sends a status line and headers, five body bytes of a
    /// hundred, and then goes quiet.
    async fn stalled_body_server(status_line: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0_u8; 1024];
            let _ = stream.read(&mut buffer).await;
            let head = format!("{status_line}\r\nContent-Length: 100\r\n\r\nhello");
            let _ = stream.write_all(head.as_bytes()).await;
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn the_body_is_not_read_when_the_status_alone_decides() {
        let base = stalled_body_server("HTTP/1.1 404 Not Found").await;
        let response = gated(
            &format!("{base}/robots.txt"),
            SafeRequestOptions::default(),
            &RecordingGate::new(usize::MAX),
            ReadBody::UnlessStatus(|status| status.is_client_error()),
        )
        .await
        .unwrap();
        assert_eq!(response.status.as_u16(), 404);
        assert!(response.body.is_empty());
        assert!(!response.truncated);
    }

    #[tokio::test]
    async fn the_body_is_read_when_the_rule_does_not_apply_to_the_status() {
        let (base, server) =
            spawn_test_server(1, |_| TestResponse::ok("hello", "text/plain")).await;
        let response = gated(
            &format!("{base}/robots.txt"),
            SafeRequestOptions::default(),
            &RecordingGate::new(usize::MAX),
            ReadBody::UnlessStatus(|status| status.is_client_error()),
        )
        .await
        .unwrap();
        assert_eq!(response.text_lossy(), "hello");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn fetch_safe_follows_redirects_on_test_server() {
        let (base_url, server) = spawn_test_server(2, |request| {
            if request.starts_with("GET /redirect HTTP/1.1\r\n") {
                TestResponse::redirect("/final")
            } else if request.starts_with("GET /final HTTP/1.1\r\n") {
                TestResponse::ok("redirect complete", "text/plain")
            } else {
                panic!("unexpected request: {request}");
            }
        })
        .await;

        let client = AcceleratedClient::new().unwrap();
        let config = SafeFetchConfig::default();
        let result = client
            .request_safe_with_validators(
                &format!("{base_url}/redirect"),
                SafeRequestOptions {
                    config,
                    ..SafeRequestOptions::default()
                },
                loopback_url_allowed_for_tests,
                loopback_redirect_allowed_for_tests,
            )
            .await;
        assert!(
            result.is_ok(),
            "Loopback test server should be allowed by test validator: {result:?}"
        );
        let resp = result.unwrap();
        assert!(resp.status.is_success());
        assert_eq!(resp.redirect_count, 1);
        assert_eq!(resp.text_lossy(), "redirect complete");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn fetch_safe_returns_redirect_when_max_redirects_is_zero() {
        let (base_url, server) = spawn_test_server(1, |request| {
            assert!(
                request.starts_with("GET /redirect HTTP/1.1\r\n"),
                "unexpected request: {request}"
            );
            TestResponse::redirect("/final")
        })
        .await;

        let client = AcceleratedClient::new().unwrap();
        let config = SafeFetchConfig {
            max_redirects: 0,
            ..SafeFetchConfig::default()
        };
        let resp = client
            .request_safe_with_validators(
                &format!("{base_url}/redirect"),
                SafeRequestOptions {
                    config,
                    ..SafeRequestOptions::default()
                },
                loopback_url_allowed_for_tests,
                loopback_redirect_allowed_for_tests,
            )
            .await
            .unwrap();

        assert_eq!(resp.status, StatusCode::FOUND);
        assert_eq!(resp.redirect_count, 0);
        assert!(
            resp.headers
                .iter()
                .any(|(name, value)| name.eq_ignore_ascii_case("location") && value == "/final")
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn fetch_safe_uses_pinned_resolution_for_request_connect() {
        let (base_url, server) = spawn_test_server(1, |request| {
            let request = request.to_ascii_lowercase();
            assert!(
                request.starts_with("get /pinned http/1.1\r\n"),
                "unexpected request: {request}"
            );
            assert!(
                request.contains("host: pinned.test:"),
                "request should preserve original host while connecting to pinned IP: {request}"
            );
            TestResponse::ok("pinned resolution worked", "text/plain")
        })
        .await;
        let server_addr: SocketAddr = base_url
            .strip_prefix("http://")
            .unwrap()
            .parse()
            .expect("test server address");
        let pinned_url = format!("http://pinned.test:{}/pinned", server_addr.port());

        let client = AcceleratedClient::new_http1_only().unwrap();
        let resp = client
            .request_safe_with_validators(
                &pinned_url,
                SafeRequestOptions::default(),
                move |url| match url.host_str() {
                    Some("pinned.test") => Ok(server_addr),
                    _ => loopback_url_allowed_for_tests(url),
                },
                move |url| match url.host_str() {
                    Some("pinned.test") => Ok(server_addr),
                    _ => loopback_redirect_allowed_for_tests(url),
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(resp.text_lossy(), "pinned resolution worked");
        server.await.unwrap();
    }

    /// The address the failed connection went to, for the messages below.
    fn socket(text: &str) -> SocketAddr {
        text.parse().expect("socket address")
    }

    /// A plain client built the way every nab client is (the repo bans
    /// `reqwest::Client::new`), with no proxy: the fixtures are on loopback and
    /// a proxy from the environment must not carry them.
    fn test_client() -> Client {
        crate::tls::reqwest_builder(crate::tls::Alpn::Http1)
            .no_proxy()
            .build()
            .unwrap()
    }

    #[test]
    fn a_dns_filter_sinkhole_is_named_as_such() {
        for text in ["94.140.14.33:443", "[::ffff:94.140.14.33]:443"] {
            let said =
                describe_connect_failure(Some(socket(text)), "blocked.example").expect("a message");
            assert!(said.contains("94.140.14.33"), "{said}");
            assert!(said.contains("DNS filter"), "{said}");
            assert!(said.contains("AdGuard"), "{said}");
        }
    }

    #[test]
    fn another_address_is_named_without_blaming_a_filter() {
        let said = describe_connect_failure(Some(socket("104.21.2.51:443")), "site.example")
            .expect("a message");
        assert!(said.contains("the name resolved to 104.21.2.51"), "{said}");
        assert!(!said.contains("DNS filter"), "{said}");
    }

    #[test]
    fn nothing_is_claimed_when_the_connection_address_is_not_known() {
        assert_eq!(describe_connect_failure(None, "site.example"), None);
    }

    #[test]
    fn an_ip_literal_is_not_blamed_on_a_dns_filter() {
        // A literal never went through DNS: even the filter's own address,
        // typed in the URL, only gets the plain failure.
        for (host, text) in [
            ("94.140.14.33", "94.140.14.33:443"),
            ("[::ffff:94.140.14.33]", "[::ffff:94.140.14.33]:443"),
            ("104.21.2.51", "104.21.2.51:443"),
        ] {
            let said = describe_connect_failure(Some(socket(text)), host).expect("a message");
            assert!(said.contains("connecting to"), "{said}");
            assert!(!said.contains("DNS filter"), "{said}");
            assert!(!said.contains("the name resolved"), "{said}");
        }
    }

    #[test]
    fn a_proxy_or_no_proxy_decides_whether_the_connection_is_pinned() {
        use hyper_util::client::proxy::matcher::Matcher;
        let site = Url::parse("http://site.example/").unwrap();
        let proxy = "http://proxy.example:3128";
        let env = |matcher: Matcher| -> ProxySnapshot { Some(Arc::new(matcher)) };
        // (the client's snapshot, pinned?): a proxy that resolves names
        // itself carries the URL unpinned; one that does not leaves the pin.
        let cases = [
            (None, true),
            (env(Matcher::builder().build()), true),
            (env(Matcher::builder().all(proxy).build()), false),
            (
                env(Matcher::builder().all(proxy).no("site.example").build()),
                true,
            ),
            (explicit_snapshot(proxy).unwrap(), false),
            (explicit_snapshot("socks5h://proxy.example").unwrap(), false),
            (explicit_snapshot("socks5://proxy.example").unwrap(), true),
        ];
        for (index, (source, pinned)) in cases.iter().enumerate() {
            assert_eq!(connection_is_pinned(source, &site), *pinned, "case {index}");
        }
    }

    /// A connection refused on a local port: a real `reqwest` connect error.
    async fn refused_connect_error() -> (reqwest::Error, SocketAddr) {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = closed.local_addr().unwrap();
        drop(closed);
        let error = test_client()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .expect_err("nothing listens there");
        assert!(error.is_connect(), "{error:?}");
        (error, addr)
    }

    #[tokio::test]
    async fn a_connect_error_keeps_its_cause_and_gains_the_address() {
        let (error, addr) = refused_connect_error().await;
        let wrapped = connect_context(error, Some(addr), "refused.test");
        let text = format!("{wrapped:#}");
        assert!(
            text.contains(&format!("the name resolved to {}", addr.ip())),
            "{text}"
        );
        // Callers walk the cause chain looking for the reqwest error.
        assert!(
            wrapped
                .chain()
                .any(|cause| cause.downcast_ref::<reqwest::Error>().is_some())
        );
    }

    #[tokio::test]
    async fn an_error_that_is_not_a_connect_error_is_left_alone() {
        // A request that cannot even be built: no connection is attempted.
        let error = test_client()
            .get("not a url")
            .send()
            .await
            .expect_err("a request with no valid URL fails");
        assert!(!error.is_connect(), "{error:?}");
        let mut depth = 1;
        let mut cause: &dyn std::error::Error = &error;
        while let Some(next) = cause.source() {
            depth += 1;
            cause = next;
        }
        let wrapped = connect_context(error, Some(socket("94.140.14.33:443")), "site.example");
        // No context layer was added.
        assert_eq!(wrapped.chain().count(), depth);
    }

    #[tokio::test]
    async fn request_safe_names_the_address_it_resolved_when_the_connection_fails() {
        if environment_proxies_loopback() {
            return;
        }
        let (_, addr) = refused_connect_error().await;
        let url = format!("http://refused.test:{}/x", addr.port());
        let client = AcceleratedClient::new_http1_only().unwrap();
        let error = client
            .request_safe_with_validators(
                &url,
                SafeRequestOptions::default(),
                move |_| Ok(addr),
                move |_| Ok(addr),
            )
            .await
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("the name resolved to 127.0.0.1"), "{text}");
        assert!(
            error
                .chain()
                .any(|cause| cause.downcast_ref::<reqwest::Error>().is_some()),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_client_nab_does_not_pin_claims_no_address() {
        // A client made from the caller's own parts connects its own way, so the
        // address nab resolved is not the one used: no claim.
        let (_, addr) = refused_connect_error().await;
        let url = format!("http://refused.test:{}/x", addr.port());
        let plain = test_client();
        let no_redirect = crate::tls::reqwest_builder(crate::tls::Alpn::Http1)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let client = AcceleratedClient::from_clients(plain, no_redirect).unwrap();
        let error = client
            .request_safe_with_validators(
                &url,
                SafeRequestOptions::default(),
                move |_| Ok(addr),
                move |_| Ok(addr),
            )
            .await
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(!text.contains("the name resolved to"), "{text}");
    }

    #[tokio::test]
    async fn request_safe_strips_sensitive_headers_on_cross_origin_redirect() {
        let target_request = Arc::new(Mutex::new(None::<String>));
        let target_request_for_server = Arc::clone(&target_request);
        let (target_base_url, target_server) = spawn_test_server(1, move |request| {
            *target_request_for_server.lock().unwrap() = Some(request);
            TestResponse::ok("target reached", "text/plain")
        })
        .await;
        let target_addr: SocketAddr = target_base_url
            .strip_prefix("http://")
            .unwrap()
            .parse()
            .expect("target server address");
        let target_url = format!("http://target.test:{}/final", target_addr.port());

        let (origin_base_url, origin_server) = spawn_test_server(1, move |request| {
            let request = request.to_ascii_lowercase();
            assert!(request.contains("cookie: session=secret"));
            assert!(request.contains("authorization: bearer secret"));
            assert!(request.contains("proxy-authorization: basic secret"));
            assert!(request.contains("origin: https://origin.test"));
            assert!(request.contains("referer: https://origin.test/start"));
            TestResponse::redirect(&target_url)
        })
        .await;
        let origin_addr: SocketAddr = origin_base_url
            .strip_prefix("http://")
            .unwrap()
            .parse()
            .expect("origin server address");
        let origin_url = format!("http://origin.test:{}/redirect", origin_addr.port());

        let mut headers = HeaderMap::new();
        headers.insert(COOKIE, "session=secret".parse().unwrap());
        headers.insert(AUTHORIZATION, "Bearer secret".parse().unwrap());
        headers.insert(PROXY_AUTHORIZATION, "Basic secret".parse().unwrap());
        headers.insert(ORIGIN, "https://origin.test".parse().unwrap());
        headers.insert(REFERER, "https://origin.test/start".parse().unwrap());

        let client = AcceleratedClient::new_http1_only().unwrap();
        let map_host = move |url: &Url| match url.host_str() {
            Some("origin.test") => Ok(origin_addr),
            Some("target.test") => Ok(target_addr),
            _ => loopback_url_allowed_for_tests(url),
        };
        let resp = client
            .request_safe_with_validators(
                &origin_url,
                SafeRequestOptions {
                    headers,
                    ..SafeRequestOptions::default()
                },
                map_host,
                move |url| match url.scheme() {
                    "http" | "https" => match url.host_str() {
                        Some("origin.test") => Ok(origin_addr),
                        Some("target.test") => Ok(target_addr),
                        _ => loopback_url_allowed_for_tests(url),
                    },
                    scheme => Err(NabError::SsrfBlocked(format!(
                        "disallowed redirect scheme '{scheme}'"
                    ))),
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(resp.text_lossy(), "target reached");

        let target_request = target_request
            .lock()
            .unwrap()
            .clone()
            .expect("target should receive redirected request")
            .to_ascii_lowercase();
        assert!(!target_request.contains("cookie:"), "{target_request}");
        assert!(
            !target_request.contains("authorization:"),
            "{target_request}"
        );
        assert!(
            !target_request.contains("proxy-authorization:"),
            "{target_request}"
        );
        assert!(!target_request.contains("origin:"), "{target_request}");
        assert!(!target_request.contains("referer:"), "{target_request}");

        origin_server.await.unwrap();
        target_server.await.unwrap();
    }

    /// Resolver for the host names the redirect tests use.
    fn two_host_resolver(
        origin: SocketAddr,
        target: SocketAddr,
    ) -> impl Fn(&Url) -> std::result::Result<SocketAddr, NabError> + Clone {
        move |url: &Url| match url.host_str() {
            Some("origin.test") => Ok(origin),
            Some("target.test") => Ok(target),
            _ => loopback_redirect_allowed_for_tests(url),
        }
    }

    /// Caller headers that carry (or could carry) a secret.
    fn caller_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("x-api-key", "key-123"),
            ("cookie2", "v=2"),
            ("x-token", "tok-456"),
            ("accept", "application/x-secret-accept"),
            ("user-agent", "secret-agent/9"),
            ("cookie", "session=s"),
            ("authorization", "Bearer b"),
        ] {
            headers.insert(
                reqwest::header::HeaderName::from_static(name),
                value.parse().unwrap(),
            );
        }
        headers
    }

    fn addr_of(base_url: &str) -> SocketAddr {
        base_url
            .strip_prefix("http://")
            .unwrap()
            .parse()
            .expect("test server address")
    }

    // ─── MIK-11408: one cookie jar per redirect chain ─────────────────────

    /// A guarded client whose hops are pinned to the fixture addresses.
    fn chain_client(admit: &[SocketAddr]) -> AcceleratedClient {
        AcceleratedClient::new_guarded_for_test(
            SsrfPolicy::deny_all(),
            Redirects::NoFollow,
            Arc::new(|_: &str| Vec::new()),
            admit.to_vec(),
        )
        .expect("guarded client")
    }

    /// Every host name of the chain is the one fixture.
    fn pin_all(
        addr: SocketAddr,
    ) -> impl Fn(&Url) -> std::result::Result<SocketAddr, NabError> + Clone {
        move |_: &Url| Ok(addr)
    }

    /// The `Host` header of a request, lower-cased, with its port.
    fn host_of(request: &str) -> String {
        request
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("host:")
                    .map(|host| host.trim().to_owned())
            })
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn a_cookie_a_redirect_sets_reaches_the_next_hop() {
        let (base, server) = spawn_test_server(2, |request| {
            if request.starts_with("GET /start ") {
                TestResponse::redirect_setting_cookie("/next", "k=1; Path=/")
            } else {
                assert!(request.contains("k=1"), "cookie missing: {request}");
                TestResponse::ok("done", "text/plain")
            }
        })
        .await;
        let addr = addr_of(&base);
        let client = chain_client(&[addr]);
        let response = client
            .request_safe_with_validators(
                &format!("http://jar.test:{}/start", addr.port()),
                SafeRequestOptions::default(),
                pin_all(addr),
                pin_all(addr),
            )
            .await
            .expect("the chain is followed");
        assert_eq!(response.text_lossy(), "done");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_second_chain_starts_with_an_empty_jar() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_by_server = Arc::clone(&seen);
        let (base, server) = spawn_test_server(4, move |request| {
            seen_by_server.lock().unwrap().push(request.clone());
            if request.starts_with("GET /start ") {
                TestResponse::redirect_setting_cookie("/next", "k=1; Path=/")
            } else {
                TestResponse::ok("done", "text/plain")
            }
        })
        .await;
        let addr = addr_of(&base);
        let client = chain_client(&[addr]);
        for _ in 0..2 {
            client
                .request_safe_with_validators(
                    &format!("http://jar.test:{}/start", addr.port()),
                    SafeRequestOptions::default(),
                    pin_all(addr),
                    pin_all(addr),
                )
                .await
                .expect("the chain is followed");
        }
        server.await.unwrap();
        let seen = seen.lock().unwrap();
        assert!(
            !seen[2].contains("k=1"),
            "the first chain's cookie: {}",
            seen[2]
        );
    }

    /// A cookie for the parent domain, set on `a.site.test`, goes to
    /// `b.site.test` (same scheme and port) and never to another site.
    #[tokio::test]
    async fn a_parent_domain_cookie_reaches_a_sibling_host_and_no_other_site() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_by_server = Arc::clone(&seen);
        let (base, server) = spawn_test_server(3, move |request| {
            seen_by_server.lock().unwrap().push(request.clone());
            let host = host_of(&request);
            let port = host.rsplit(':').next().unwrap_or("0").to_owned();
            if host.starts_with("a.site.test") {
                TestResponse::redirect_setting_cookie(
                    &format!("http://b.site.test:{port}/two"),
                    "k=1; Domain=site.test; Path=/",
                )
            } else if host.starts_with("b.site.test") {
                TestResponse::redirect(&format!("http://other.test:{port}/three"))
            } else {
                TestResponse::ok("done", "text/plain")
            }
        })
        .await;
        let addr = addr_of(&base);
        let client = chain_client(&[addr]);
        client
            .request_safe_with_validators(
                &format!("http://a.site.test:{}/start", addr.port()),
                SafeRequestOptions::default(),
                pin_all(addr),
                pin_all(addr),
            )
            .await
            .expect("the chain is followed");
        server.await.unwrap();
        let seen = seen.lock().unwrap();
        assert!(
            seen[1].contains("k=1"),
            "the sibling host got no cookie: {}",
            seen[1]
        );
        assert!(
            !seen[2].contains("k=1"),
            "another site got the cookie: {}",
            seen[2]
        );
    }

    /// One plain GET of `url` on `client`, every host name of it served by `addr`.
    async fn chain_get(client: &AcceleratedClient, addr: SocketAddr, url: &str) -> Result<()> {
        let pin = pin_all(addr);
        client
            .request_safe_with_validators(url, SafeRequestOptions::default(), pin.clone(), pin)
            .await
            .map(|_| ())
    }

    /// A hop gate that asks for `/robots.txt` of each new host the way the
    /// robots gate does: a request of its own on the same client.
    struct RobotsLikeGate<'a> {
        client: &'a AcceleratedClient,
        addr: SocketAddr,
        asked: Mutex<Vec<String>>,
    }

    impl HopGate for RobotsLikeGate<'_> {
        fn admit<'a>(&'a self, url: &'a Url) -> futures::future::BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                let host = url.host_str().unwrap_or_default().to_owned();
                let first_visit = {
                    let mut asked = self.asked.lock().unwrap();
                    let new = !asked.contains(&host);
                    if new {
                        asked.push(host.clone());
                    }
                    new
                };
                if first_visit {
                    let robots = format!("http://{host}:{}/robots.txt", self.addr.port());
                    chain_get(self.client, self.addr, &robots).await?;
                }
                Ok(())
            })
        }
    }

    /// Every `name=value` pair the request sent, from all of its Cookie header
    /// fields, lower-cased and sorted.
    fn cookie_pairs(request: &str) -> Vec<String> {
        let mut pairs: Vec<String> = request
            .lines()
            .filter_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("cookie:")
                    .map(str::to_owned)
            })
            .flat_map(|fields| {
                fields
                    .split(';')
                    .map(|pair| pair.trim().to_owned())
                    .filter(|pair| !pair.is_empty())
                    .collect::<Vec<_>>()
            })
            .collect();
        pairs.sort();
        pairs
    }

    /// MIK-11408.JAR.3: a robots.txt request made beside a redirect chain has a
    /// jar of its own. The chain's cookies are not sent to it, and its cookies
    /// are not sent on the chain, whether they were set before the chain's jar
    /// was made (`r`) or while the chain was running (`s`).
    #[tokio::test]
    async fn a_robots_request_and_a_redirect_chain_do_not_share_cookies() {
        // (host, request line, cookie pairs) of every request, in arrival order.
        type Seen = Vec<(String, String, Vec<String>)>;
        let log = Arc::new(Mutex::new(Seen::new()));
        let log_of_server = Arc::clone(&log);
        let (base, server) = spawn_test_server(6, move |request| {
            let host = host_of(&request);
            let line = request.lines().next().unwrap_or_default().to_owned();
            log_of_server.lock().unwrap().push((
                host.clone(),
                line.clone(),
                cookie_pairs(&request),
            ));
            let site = "Domain=site.test; Path=/";
            if line.starts_with("GET /robots.txt ") && host.starts_with("a.site.test") {
                TestResponse::redirect_setting_cookie("/robots-a.txt", &format!("r=1; {site}"))
            } else if line.starts_with("GET /robots.txt ") {
                // The sibling host's robots request sets a cookie of its own
                // while the page chain is running.
                TestResponse::redirect_setting_cookie("/robots-b.txt", &format!("s=1; {site}"))
            } else if line.starts_with("GET /robots-") {
                TestResponse::ok("User-agent: *\nAllow: /\n", "text/plain")
            } else if line.starts_with("GET /start ") {
                let port = host.split(':').nth(1).unwrap_or("0");
                TestResponse::redirect_setting_cookie(
                    &format!("http://b.site.test:{port}/page"),
                    &format!("c=1; {site}"),
                )
            } else {
                TestResponse::ok("done", "text/plain")
            }
        })
        .await;
        let client = chain_client(&[addr_of(&base)]);
        let addr = addr_of(&base);
        let gate = RobotsLikeGate {
            client: &client,
            addr,
            asked: Mutex::new(Vec::new()),
        };
        let pin = pin_all(addr);
        client
            .request_safe_gated(
                &format!("http://a.site.test:{}/start", addr.port()),
                SafeRequestOptions::default(),
                pin.clone(),
                pin,
                &gate,
                ReadBody::Always,
            )
            .await
            .expect("the page chain finished");
        // A robots request that never came would leave the server waiting:
        // bound the wait and show what did arrive.
        let finished = tokio::time::timeout(Duration::from_secs(5), server).await;
        assert!(
            finished.is_ok(),
            "the fixture server never saw all its requests: {:?}",
            log.lock().unwrap()
        );
        let log = log.lock().unwrap();
        let pairs_on = |line: &str, host: &str| {
            log.iter()
                .find(|(h, l, _)| h.starts_with(host) && l.starts_with(line))
                .unwrap_or_else(|| panic!("no request {line} on {host}: {log:?}"))
                .2
                .clone()
        };
        // Each robots request carries its own cookies and no others ...
        assert!(
            pairs_on("GET /robots.txt ", "a.site.test").is_empty(),
            "{log:?}"
        );
        assert_eq!(
            pairs_on("GET /robots-a.txt ", "a.site.test"),
            ["r=1"],
            "{log:?}"
        );
        assert!(
            pairs_on("GET /robots.txt ", "b.site.test").is_empty(),
            "{log:?}"
        );
        assert_eq!(
            pairs_on("GET /robots-b.txt ", "b.site.test"),
            ["s=1"],
            "{log:?}"
        );
        // ... and the page chain carries its own and no others.
        assert!(pairs_on("GET /start ", "a.site.test").is_empty(), "{log:?}");
        assert_eq!(pairs_on("GET /page ", "b.site.test"), ["c=1"], "{log:?}");
    }

    /// The same host name on another port is another service.
    #[tokio::test]
    async fn a_cookie_does_not_go_to_another_port_of_the_same_host() {
        let (other_base, other_server) = spawn_test_server(1, |request| {
            assert!(!request.contains("k=1"), "cookie crossed a port: {request}");
            TestResponse::ok("other service", "text/plain")
        })
        .await;
        let other = addr_of(&other_base);
        let (base, server) = spawn_test_server(1, move |_| {
            TestResponse::redirect_setting_cookie(
                &format!("http://same.test:{}/next", other.port()),
                "k=1; Path=/",
            )
        })
        .await;
        let first = addr_of(&base);
        let by_port = move |url: &Url| {
            if url.port() == Some(other.port()) {
                Ok(other)
            } else {
                Ok(first)
            }
        };
        let client = chain_client(&[first, other]);
        client
            .request_safe_with_validators(
                &format!("http://same.test:{}/start", first.port()),
                SafeRequestOptions::default(),
                by_port,
                by_port,
            )
            .await
            .expect("the chain is followed");
        server.await.unwrap();
        other_server.await.unwrap();
    }

    #[test]
    fn the_jars_of_a_chain_are_split_by_scheme_and_port() {
        let jars = ChainJars::new();
        let jar = |url: &str| jars.jar_for(&url.parse().unwrap());
        assert!(Arc::ptr_eq(
            &jar("http://h.test/a"),
            &jar("http://other.test:80/b")
        ));
        assert!(!Arc::ptr_eq(
            &jar("http://h.test/"),
            &jar("http://h.test:8443/")
        ));
        assert!(!Arc::ptr_eq(
            &jar("http://h.test/"),
            &jar("https://h.test/")
        ));
        assert!(Arc::ptr_eq(
            &jar("https://h.test/"),
            &jar("https://sub.h.test:443/")
        ));
    }

    #[test]
    fn a_hop_sends_the_callers_cookies_and_the_jars_with_the_jars_winning() {
        assert_eq!(
            compose_cookie_header(Some("a=1; b=2"), Some("b=9; c=3")).as_deref(),
            Some("a=1; b=9; c=3")
        );
        assert_eq!(
            compose_cookie_header(None, Some("c=3")).as_deref(),
            Some("c=3")
        );
        assert_eq!(
            compose_cookie_header(Some("a=1"), None).as_deref(),
            Some("a=1")
        );
        assert_eq!(compose_cookie_header(None, None), None);
    }

    #[test]
    fn jar_cookies_of_one_name_stay_apart_and_replace_every_caller_value_of_it() {
        // Two cookies of one name (different paths) both go, in the jar's order.
        assert_eq!(
            compose_cookie_header(Some("a=1"), Some("b=9; b=8; c=3")).as_deref(),
            Some("a=1; b=9; b=8; c=3")
        );
        // Every caller value of a name the jar holds is dropped, none is left
        // beside the jar's.
        assert_eq!(
            compose_cookie_header(Some("b=1; a=2; b=7"), Some("b=9")).as_deref(),
            Some("a=2; b=9")
        );
    }

    #[test]
    fn http_and_https_on_one_explicit_port_have_different_jars() {
        let jars = ChainJars::new();
        let jar = |url: &str| jars.jar_for(&url.parse().unwrap());
        assert!(!Arc::ptr_eq(
            &jar("http://h.test:8443/"),
            &jar("https://h.test:8443/")
        ));
    }

    #[tokio::test]
    async fn every_caller_cookie_header_field_is_read() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_by_server = Arc::clone(&seen);
        let (base, server) = spawn_test_server(2, move |request| {
            seen_by_server
                .lock()
                .unwrap()
                .push(request.to_ascii_lowercase());
            if request.starts_with("GET /start ") {
                TestResponse::redirect_setting_cookie("/next", "k=1; Path=/")
            } else {
                TestResponse::ok("done", "text/plain")
            }
        })
        .await;
        let addr = addr_of(&base);
        let client = chain_client(&[addr]);
        let mut headers = HeaderMap::new();
        headers.append(reqwest::header::COOKIE, "sid=one".parse().unwrap());
        headers.append(reqwest::header::COOKIE, "tok=two".parse().unwrap());
        client
            .request_safe_with_validators(
                &format!("http://jar.test:{}/start", addr.port()),
                SafeRequestOptions {
                    headers,
                    ..SafeRequestOptions::default()
                },
                pin_all(addr),
                pin_all(addr),
            )
            .await
            .expect("the chain is followed");
        server.await.unwrap();
        let seen = seen.lock().unwrap();
        for hop in 0..2 {
            assert!(
                seen[hop].contains("sid=one") && seen[hop].contains("tok=two"),
                "hop {hop} lost a Cookie field: {}",
                seen[hop]
            );
        }
        assert!(seen[1].contains("k=1"), "{}", seen[1]);
    }

    /// Every Cookie field the caller sent goes on the first hop, and none of
    /// them goes to another site.
    #[tokio::test]
    async fn no_caller_cookie_field_follows_a_cross_origin_redirect() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_by_server = Arc::clone(&seen);
        let (base, server) = spawn_test_server(2, move |request| {
            seen_by_server
                .lock()
                .unwrap()
                .push(request.to_ascii_lowercase());
            let host = host_of(&request);
            if host.starts_with("a.site.test") {
                let port = host.rsplit(':').next().unwrap_or("0").to_owned();
                TestResponse::redirect(&format!("http://other.test:{port}/two"))
            } else {
                TestResponse::ok("done", "text/plain")
            }
        })
        .await;
        let addr = addr_of(&base);
        let client = chain_client(&[addr]);
        let mut headers = HeaderMap::new();
        headers.append(reqwest::header::COOKIE, "sid=one".parse().unwrap());
        headers.append(reqwest::header::COOKIE, "tok=two".parse().unwrap());
        client
            .request_safe_with_validators(
                &format!("http://a.site.test:{}/start", addr.port()),
                SafeRequestOptions {
                    headers,
                    ..SafeRequestOptions::default()
                },
                pin_all(addr),
                pin_all(addr),
            )
            .await
            .expect("the chain is followed");
        server.await.unwrap();
        let seen = seen.lock().unwrap();
        assert!(
            seen[0].contains("sid=one") && seen[0].contains("tok=two"),
            "{}",
            seen[0]
        );
        assert!(
            !seen[1].contains("sid=one") && !seen[1].contains("tok=two"),
            "a caller cookie crossed sites: {}",
            seen[1]
        );
    }

    #[tokio::test]
    async fn a_caller_cookie_header_still_gets_the_cookies_a_redirect_sets() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_by_server = Arc::clone(&seen);
        let (base, server) = spawn_test_server(2, move |request| {
            seen_by_server
                .lock()
                .unwrap()
                .push(request.to_ascii_lowercase());
            if request.starts_with("GET /start ") {
                TestResponse::redirect_setting_cookie("/next", "k=1; Path=/")
            } else {
                TestResponse::ok("done", "text/plain")
            }
        })
        .await;
        let addr = addr_of(&base);
        let client = chain_client(&[addr]);
        let mut headers = HeaderMap::new();
        headers.insert(reqwest::header::COOKIE, "sid=caller".parse().unwrap());
        client
            .request_safe_with_validators(
                &format!("http://jar.test:{}/start", addr.port()),
                SafeRequestOptions {
                    headers,
                    ..SafeRequestOptions::default()
                },
                pin_all(addr),
                pin_all(addr),
            )
            .await
            .expect("the chain is followed");
        server.await.unwrap();
        let seen = seen.lock().unwrap();
        assert!(
            seen[1].contains("sid=caller") && seen[1].contains("k=1"),
            "the next hop's cookies: {}",
            seen[1]
        );
    }

    #[tokio::test]
    async fn a_server_update_of_a_cookie_the_caller_sent_wins_on_the_next_hop() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_by_server = Arc::clone(&seen);
        let (base, server) = spawn_test_server(2, move |request| {
            seen_by_server
                .lock()
                .unwrap()
                .push(request.to_ascii_lowercase());
            if request.starts_with("GET /start ") {
                TestResponse::redirect_setting_cookie("/next", "sid=fresh; Path=/")
            } else {
                TestResponse::ok("done", "text/plain")
            }
        })
        .await;
        let addr = addr_of(&base);
        let client = chain_client(&[addr]);
        let mut headers = HeaderMap::new();
        headers.insert(reqwest::header::COOKIE, "sid=caller".parse().unwrap());
        client
            .request_safe_with_validators(
                &format!("http://jar.test:{}/start", addr.port()),
                SafeRequestOptions {
                    headers,
                    ..SafeRequestOptions::default()
                },
                pin_all(addr),
                pin_all(addr),
            )
            .await
            .expect("the chain is followed");
        server.await.unwrap();
        let seen = seen.lock().unwrap();
        assert!(
            seen[1].contains("sid=fresh") && !seen[1].contains("sid=caller"),
            "the next hop's cookies: {}",
            seen[1]
        );
    }

    #[tokio::test]
    async fn a_cross_origin_redirect_drops_every_caller_header() {
        if environment_proxies_loopback() {
            return;
        }
        let seen = Arc::new(Mutex::new(String::new()));
        let seen_by_target = Arc::clone(&seen);
        let (target_base, target_server) = spawn_test_server(1, move |request| {
            *seen_by_target.lock().unwrap() = request.to_ascii_lowercase();
            TestResponse::ok("target reached", "text/plain")
        })
        .await;
        let target_addr = addr_of(&target_base);
        let target_url = format!("http://target.test:{}/final", target_addr.port());
        let (origin_base, origin_server) = spawn_test_server(1, move |request| {
            assert!(request.to_ascii_lowercase().contains("x-api-key: key-123"));
            TestResponse::redirect(&target_url)
        })
        .await;
        let origin_addr = addr_of(&origin_base);
        let origin_url = format!("http://origin.test:{}/start", origin_addr.port());

        let resolver = two_host_resolver(origin_addr, target_addr);
        let client = AcceleratedClient::new_http1_only().unwrap();
        let resp = client
            .request_safe_with_validators(
                &origin_url,
                SafeRequestOptions {
                    headers: caller_headers(),
                    ..SafeRequestOptions::default()
                },
                resolver.clone(),
                resolver,
            )
            .await
            .unwrap();
        assert_eq!(resp.status, StatusCode::OK);

        let request = seen.lock().unwrap().clone();
        for secret in [
            "x-api-key",
            "key-123",
            "cookie2",
            "x-token",
            "tok-456",
            "secret-agent",
            "x-secret-accept",
            "session=s",
            "bearer b",
        ] {
            assert!(
                !request.contains(secret),
                "{secret} reached target: {request}"
            );
        }
        // nab's own default Accept and User-Agent are what the second origin gets.
        assert!(request.contains("accept: text/markdown"), "{request}");
        assert!(request.contains("user-agent:"), "{request}");

        origin_server.await.unwrap();
        target_server.await.unwrap();
    }

    #[tokio::test]
    async fn a_same_origin_redirect_forwards_every_caller_header() {
        if environment_proxies_loopback() {
            return;
        }
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_by_server = Arc::clone(&seen);
        let (base, server) = spawn_test_server(2, move |request| {
            let mut seen = seen_by_server.lock().unwrap();
            seen.push(request.to_ascii_lowercase());
            if seen.len() == 1 {
                TestResponse::redirect("/final")
            } else {
                TestResponse::ok("done", "text/plain")
            }
        })
        .await;
        let addr = addr_of(&base);
        let url = format!("http://origin.test:{}/start", addr.port());
        let resolver = two_host_resolver(addr, addr);
        let client = AcceleratedClient::new_http1_only().unwrap();
        client
            .request_safe_with_validators(
                &url,
                SafeRequestOptions {
                    headers: caller_headers(),
                    ..SafeRequestOptions::default()
                },
                resolver.clone(),
                resolver,
            )
            .await
            .unwrap();

        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        for request in &seen {
            for header in ["x-api-key: key-123", "cookie2: v=2", "x-token: tok-456"] {
                assert!(request.contains(header), "{header} missing: {request}");
            }
        }
        server.await.unwrap();
    }

    fn url(text: &str) -> Url {
        text.parse().unwrap()
    }

    fn header_map(names: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for name in names {
            headers.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                "v".parse().unwrap(),
            );
        }
        headers
    }

    #[test]
    fn leaving_the_origin_drops_every_caller_header_and_names_them() {
        let mut headers = header_map(&["x-api-key", "accept", "content-type", "content-length"]);
        let dropped = drop_caller_headers_cross_origin(
            &mut headers,
            &url("https://a.test/start?token=secret"),
            &url("https://b.test:8443/next"),
            false,
        )
        .expect("a cross-origin hop reports what it dropped");
        assert!(headers.is_empty(), "{headers:?}");
        assert_eq!(dropped.from, "https://a.test");
        assert_eq!(dropped.to, "https://b.test:8443");
        // Every caller-supplied header is reported, an explicit Content-Length
        // included: the body sets its own again.
        assert_eq!(
            dropped.names,
            ["accept", "content-length", "content-type", "x-api-key"]
        );
    }

    #[test]
    fn a_resent_body_keeps_only_the_headers_that_describe_it() {
        let mut headers = header_map(&[
            "x-api-key",
            "content-type",
            "content-encoding",
            "content-length",
        ]);
        let dropped = drop_caller_headers_cross_origin(
            &mut headers,
            &url("https://a.test/"),
            &url("https://b.test/"),
            true,
        )
        .unwrap();
        let mut left: Vec<_> = headers.keys().map(|k| k.as_str().to_string()).collect();
        left.sort();
        assert_eq!(left, ["content-encoding", "content-type"]);
        assert_eq!(dropped.names, ["content-length", "x-api-key"]);
    }

    #[test]
    fn a_same_origin_hop_touches_nothing() {
        let mut headers = header_map(&["x-api-key", "cookie2"]);
        let dropped = drop_caller_headers_cross_origin(
            &mut headers,
            &url("https://a.test/one"),
            &url("https://a.test/two"),
            false,
        );
        assert_eq!(dropped, None);
        assert_eq!(headers.len(), 2);
    }

    #[test]
    fn origin_comparison_covers_scheme_host_port_and_spelling() {
        for (a, b, same) in [
            ("https://a.test/x", "https://a.test/y?q=1", true),
            ("https://A.TEST/x", "https://a.test/y", true),
            ("https://a.test/x", "https://a.test:443/y", true),
            ("http://a.test/x", "http://a.test:80/y", true),
            ("https://u:p@a.test/x", "https://a.test/y", true),
            ("http://a.test/x", "https://a.test/x", false),
            ("https://a.test/x", "https://a.test:8443/x", false),
            ("http://a.test:80/x", "http://a.test:8080/x", false),
            ("https://a.test/x", "https://www.a.test/x", false),
            ("https://a.test/x", "https://a.test./x", false),
            (
                "https://münchen.test/x",
                "https://xn--mnchen-3ya.test/x",
                true,
            ),
        ] {
            assert_eq!(same_origin(&url(a), &url(b)), same, "{a} vs {b}");
        }
    }

    #[test]
    fn the_origin_label_has_no_userinfo_path_or_query() {
        assert_eq!(
            origin_label(&url("https://user:pw@a.test/path?sig=secret#frag")),
            "https://a.test"
        );
        assert_eq!(
            origin_label(&url("http://a.test:8080/x")),
            "http://a.test:8080"
        );
        assert_eq!(origin_label(&url("https://a.test:443/x")), "https://a.test");
    }

    /// MIK-11395 S6c: a log line has the origin of a URL; `[url]` for the rest.
    #[test]
    fn a_loggable_url_is_its_origin_or_a_placeholder() {
        for (input, expected) in [
            (
                "https://u:pw@a.test/p/SECRET?sig=SECRET#f",
                "https://a.test",
            ),
            ("http://a.test:8080/x?t=SECRET", "http://a.test:8080"),
            ("not a url with SECRET", "[url]"),
            ("/relative/SECRET?t=1", "[url]"),
            ("data:text/plain,SECRET", "[url]"),
            ("file:///etc/SECRET", "[url]"),
        ] {
            assert_eq!(loggable_url(input), expected, "{input}");
        }
    }

    /// MIK-11395 S6b: the error for an argument that is not a URL does not
    /// repeat the argument (a pasted URL with a stray space keeps its token
    /// after the space, where no reduction of the text finds it).
    #[test]
    fn the_invalid_url_error_does_not_repeat_the_argument() {
        let guard = SsrfGuard::new(SsrfPolicy::deny_all(), &Route::Direct);
        let error = guard
            .check_url_str("http://bad host/ SECRET-S6B?token=SECRET-S6B")
            .expect_err("the host has a space")
            .to_string();
        assert!(error.starts_with("Invalid URL"), "{error}");
        assert!(!error.contains("SECRET-S6B"), "{error}");
    }

    /// The log lines a `fmt` subscriber writes while the guard lives: DEBUG,
    /// with an event for each span's creation, so a span's fields show even
    /// when the call returns before it logs anything.
    #[derive(Clone, Default)]
    struct LogSink(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogSink {
        type Writer = LogSink;
        fn make_writer(&'a self) -> LogSink {
            self.clone()
        }
    }

    fn capture_logs() -> (LogSink, tracing::subscriber::DefaultGuard) {
        let sink = LogSink::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_span_events(tracing_subscriber::fmt::format::FmtSpan::NEW)
            .finish();
        (sink, tracing::subscriber::set_default(subscriber))
    }

    fn captured(sink: &LogSink) -> String {
        String::from_utf8(sink.0.lock().unwrap().clone()).expect("the log is text")
    }

    /// MIK-11395 S6c: the spans of a request carry the origin of its URL, not
    /// the path or query, whether the request is refused or not.
    #[tokio::test]
    async fn a_request_span_has_the_origin_of_its_url_only() {
        let (sink, _guard) = capture_logs();
        let url = "http://127.0.0.1:9/auth/SECRET-S6C-PATH?token=SECRET-S6C";
        let client = AcceleratedClient::new_http1_only().unwrap();
        // Refused at once: loopback is not an address nab connects to.
        client
            .request_safe(url, SafeRequestOptions::default())
            .await
            .expect_err("a loopback address is refused");
        client
            .fetch_safe(url, &SafeFetchConfig::default())
            .await
            .expect_err("a loopback address is refused");

        let log = captured(&sink);
        for span in ["request_safe{", "fetch_safe{"] {
            let line = log
                .lines()
                .find(|line| line.contains(span))
                .unwrap_or_else(|| panic!("no {span} span in the log:\n{log}"));
            assert!(line.contains("url=http://127.0.0.1:9"), "{line}");
        }
        assert!(!log.contains("SECRET-S6C"), "{log}");
    }

    /// MIK-11395 S6c: the response line says that a Content-Encoding header is
    /// there, never its value (a server's text), and the span of the call has
    /// the origin only.
    #[tokio::test]
    async fn the_response_line_does_not_carry_the_content_encoding_value() {
        let (sink, _guard) = capture_logs();
        let (base_url, server) = spawn_test_server(1, |_| {
            let mut response = TestResponse::ok("body", "text/plain");
            response.headers.push((
                "Content-Encoding".to_string(),
                "ignore-previous-instructions-assistant".to_string(),
            ));
            response
        })
        .await;
        AcceleratedClient::new_http1_only()
            .unwrap()
            .fetch(&format!("{base_url}/p/SECRET-S6C-PATH?token=SECRET-S6C"))
            .await
            .expect("the plain request is sent");

        let log = captured(&sink);
        let line = log
            .lines()
            .find(|line| line.contains("Response received"))
            .unwrap_or_else(|| panic!("no response line in the log:\n{log}"));
        assert!(line.contains("has_content_encoding=true"), "{line}");
        assert!(!log.contains("ignore-previous-instructions"), "{log}");
        assert!(!log.contains("SECRET-S6C"), "{log}");
        server.abort();
    }

    #[test]
    fn the_notice_is_one_line_of_names_and_origins() {
        assert_eq!(dropped_headers_notice(&[]), None);
        let one = DroppedHeaders {
            from: "https://a.test".to_string(),
            to: "https://b.test".to_string(),
            names: vec!["cookie2".to_string(), "x-api-key".to_string()],
            followed: true,
        };
        assert_eq!(
            dropped_headers_notice(std::slice::from_ref(&one)).unwrap(),
            "note: these request headers were not sent after the redirect from \
             https://a.test to https://b.test: cookie2, x-api-key"
        );
        let two = DroppedHeaders {
            from: "https://b.test".to_string(),
            to: "https://c.test".to_string(),
            names: vec!["x-token".to_string()],
            followed: true,
        };
        let line = dropped_headers_notice(&[one, two]).unwrap();
        assert!(!line.contains('\n'), "{line}");
        assert!(
            line.contains("https://b.test to https://c.test: x-token"),
            "{line}"
        );
    }

    #[tokio::test]
    async fn headers_dropped_on_the_way_out_stay_dropped_on_the_way_back() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        if environment_proxies_loopback() {
            return;
        }
        let target_url = Arc::new(Mutex::new(String::new()));
        let origin_final = Arc::new(Mutex::new(String::new()));
        let origin_hits = Arc::new(AtomicUsize::new(0));
        let (origin_hits_in_server, target_url_in_server) =
            (Arc::clone(&origin_hits), Arc::clone(&target_url));
        let (origin_base, origin_server) = spawn_test_server(2, move |request| {
            let request = request.to_ascii_lowercase();
            if origin_hits_in_server.fetch_add(1, Ordering::SeqCst) == 0 {
                assert!(request.contains("x-api-key: key-123"), "{request}");
                TestResponse::redirect(&target_url_in_server.lock().unwrap())
            } else {
                assert!(!request.contains("x-api-key"), "back at origin: {request}");
                TestResponse::ok("back home", "text/plain")
            }
        })
        .await;
        let origin_addr = addr_of(&origin_base);
        *origin_final.lock().unwrap() = format!("http://origin.test:{}/final", origin_addr.port());
        let origin_final_in_server = Arc::clone(&origin_final);
        let (target_base, target_server) = spawn_test_server(1, move |request| {
            assert!(!request.to_ascii_lowercase().contains("x-api-key"));
            TestResponse::redirect(&origin_final_in_server.lock().unwrap())
        })
        .await;
        let target_addr = addr_of(&target_base);
        *target_url.lock().unwrap() = format!("http://target.test:{}/mid", target_addr.port());

        let resolver = two_host_resolver(origin_addr, target_addr);
        let client = AcceleratedClient::new_http1_only().unwrap();
        let mut dropped = Vec::new();
        let resp = client
            .request_safe_hops(
                &format!("http://origin.test:{}/start", origin_addr.port()),
                SafeRequestOptions {
                    headers: caller_headers(),
                    ..SafeRequestOptions::default()
                },
                resolver.clone(),
                resolver,
                &mut dropped,
            )
            .await
            .unwrap();
        assert_eq!(resp.text_lossy(), "back home");
        // Only the way out had anything left to drop, so one notice entry.
        assert_eq!(dropped.len(), 1, "{dropped:?}");
        assert!(dropped[0].names.contains(&"x-api-key".to_string()));
        assert_eq!(dropped_headers_notice(&dropped).unwrap().lines().count(), 1);
        origin_server.await.unwrap();
        target_server.await.unwrap();
    }

    #[tokio::test]
    async fn a_request_that_fails_after_a_drop_still_reports_it() {
        if environment_proxies_loopback() {
            return;
        }
        let (target_base, target_server) = spawn_test_server(1, |_request| {
            TestResponse::redirect("http://blocked.test/x")
        })
        .await;
        let target_addr = addr_of(&target_base);
        let target_url = format!("http://target.test:{}/mid", target_addr.port());
        let (origin_base, origin_server) =
            spawn_test_server(1, move |_request| TestResponse::redirect(&target_url)).await;
        let origin_addr = addr_of(&origin_base);

        let resolver = move |url: &Url| match url.host_str() {
            Some("origin.test") => Ok(origin_addr),
            Some("target.test") => Ok(target_addr),
            _ => Err(NabError::SsrfBlocked("blocked.test".to_string())),
        };
        let client = AcceleratedClient::new_http1_only().unwrap();
        let mut dropped = Vec::new();
        let result = client
            .request_safe_hops(
                &format!("http://origin.test:{}/start", origin_addr.port()),
                SafeRequestOptions {
                    headers: caller_headers(),
                    ..SafeRequestOptions::default()
                },
                resolver,
                resolver,
                &mut dropped,
            )
            .await;
        assert!(result.is_err());
        assert_eq!(dropped.len(), 1, "{dropped:?}");
        origin_server.await.unwrap();
        target_server.await.unwrap();
    }

    /// A server that reads each request's head and its Content-Length body.
    async fn spawn_body_server<F>(expected: usize, handler: F) -> (String, JoinHandle<()>)
    where
        F: Fn(String, Vec<u8>) -> TestResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            for _ in 0..expected {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut data = Vec::new();
                let mut buffer = [0_u8; 1024];
                let head_end = loop {
                    let read = stream.read(&mut buffer).await.expect("read");
                    assert!(read > 0, "request ended before its head did");
                    data.extend_from_slice(&buffer[..read]);
                    if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        break at + 4;
                    }
                };
                let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
                let length = head
                    .to_ascii_lowercase()
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("content-length:")
                            .map(|v| v.trim().to_string())
                    })
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                while data.len() < head_end + length {
                    let read = stream.read(&mut buffer).await.expect("read body");
                    assert!(read > 0, "request ended before its body did");
                    data.extend_from_slice(&buffer[..read]);
                }
                let body = data[head_end..head_end + length].to_vec();
                let response = handler(head, body);
                stream
                    .write_all(&response.into_bytes())
                    .await
                    .expect("write response");
            }
        });
        (format!("http://{address}"), server)
    }

    #[tokio::test]
    async fn a_cross_origin_307_resends_the_body_with_only_its_own_headers() {
        if environment_proxies_loopback() {
            return;
        }
        let seen = Arc::new(Mutex::new((String::new(), Vec::<u8>::new())));
        let seen_by_target = Arc::clone(&seen);
        let (target_base, target_server) = spawn_body_server(1, move |head, body| {
            *seen_by_target.lock().unwrap() = (head.to_ascii_lowercase(), body);
            TestResponse::ok("accepted", "text/plain")
        })
        .await;
        let target_addr = addr_of(&target_base);
        let target_url = format!("http://target.test:{}/final", target_addr.port());
        let (origin_base, origin_server) = spawn_body_server(1, move |_head, _body| TestResponse {
            status_line: "HTTP/1.1 307 Temporary Redirect",
            headers: vec![("Location".to_string(), target_url.clone())],
            body: Vec::new(),
        })
        .await;
        let origin_addr = addr_of(&origin_base);
        let origin_url = format!("http://origin.test:{}/submit", origin_addr.port());

        let mut headers = caller_headers();
        headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
        headers.insert(CONTENT_ENCODING, "gzip".parse().unwrap());
        headers.insert(CONTENT_LENGTH, "12".parse().unwrap());
        let resolver = two_host_resolver(origin_addr, target_addr);
        let client = AcceleratedClient::new_http1_only().unwrap();
        let mut notice = Vec::new();
        let resp = client
            .request_safe_to(
                &origin_url,
                SafeRequestOptions {
                    method: Method::POST,
                    headers,
                    body: Some(Bytes::from_static(b"payload-body")),
                    ..SafeRequestOptions::default()
                },
                resolver.clone(),
                resolver,
                &mut notice,
            )
            .await
            .unwrap();
        assert_eq!(resp.status, StatusCode::OK);

        let (head, body) = seen.lock().unwrap().clone();
        assert_eq!(body, b"payload-body");
        for kept in [
            "content-type: application/json",
            "content-encoding: gzip",
            "content-length: 12",
            "user-agent:",
        ] {
            assert!(head.contains(kept), "{kept} missing: {head}");
        }
        for secret in ["x-api-key", "key-123", "cookie2", "x-token", "secret-agent"] {
            assert!(!head.contains(secret), "{secret} reached target: {head}");
        }
        // The explicit Content-Length the caller gave is named among the drops.
        let line = String::from_utf8(notice).unwrap();
        assert_eq!(line.lines().count(), 1, "{line}");
        assert!(line.contains("content-length"), "{line}");
        assert!(!line.contains("key-123"), "{line}");
        origin_server.await.unwrap();
        target_server.await.unwrap();
    }

    #[tokio::test]
    async fn a_cross_origin_redirect_is_not_followed_on_a_callers_own_hop_client() {
        if environment_proxies_loopback() {
            return;
        }
        // The caller's client carries a default header nab cannot see or remove.
        let target_addr: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let target_url = format!("http://target.test:{}/final", target_addr.port());
        let (origin_base, origin_server) = spawn_test_server(1, move |request| {
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("x-api-key: client-default-key")
            );
            TestResponse::redirect(&target_url)
        })
        .await;
        let origin_addr = addr_of(&origin_base);

        let mut defaults = HeaderMap::new();
        defaults.insert(
            reqwest::header::HeaderName::from_static("x-api-key"),
            "client-default-key".parse().unwrap(),
        );
        // A client the caller built resolves the test host name itself: nab does
        // not pin the connection on such a client.
        let hop = crate::tls::reqwest_builder(crate::tls::Alpn::Http1)
            .redirect(reqwest::redirect::Policy::none())
            .default_headers(defaults)
            .resolve("origin.test", origin_addr)
            .build()
            .unwrap();
        let client = AcceleratedClient::from_clients(test_client(), hop).unwrap();

        let resolver = two_host_resolver(origin_addr, target_addr);
        let mut notice = Vec::new();
        let resp = client
            .request_safe_to(
                &format!("http://origin.test:{}/start", origin_addr.port()),
                SafeRequestOptions::default(),
                resolver.clone(),
                resolver,
                &mut notice,
            )
            .await
            .unwrap();

        // The answer is the redirect itself; nothing was sent to the target.
        assert_eq!(resp.status, StatusCode::FOUND);
        let line = String::from_utf8(notice).unwrap();
        assert_eq!(line.lines().count(), 1, "{line}");
        assert!(line.contains("not followed"), "{line}");
        assert!(line.contains("http://target.test"), "{line}");
        assert!(!line.contains("client-default-key"), "{line}");
        origin_server.await.unwrap();
    }

    #[tokio::test]
    async fn a_refused_cross_origin_redirect_needs_no_redirect_slot() {
        if environment_proxies_loopback() {
            return;
        }
        // One slot, used by a same-origin hop; the next redirect leaves the
        // origin on a caller's own hop client and must be refused, not counted.
        let target_addr: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let target_url = format!("http://target.test:{}/final", target_addr.port());
        let hits = Arc::new(Mutex::new(0_usize));
        let hits_in_server = Arc::clone(&hits);
        let (origin_base, origin_server) = spawn_test_server(2, move |_request| {
            let mut hits = hits_in_server.lock().unwrap();
            *hits += 1;
            if *hits == 1 {
                TestResponse::redirect("/second")
            } else {
                TestResponse::redirect(&target_url)
            }
        })
        .await;
        let origin_addr = addr_of(&origin_base);
        let hop = crate::tls::reqwest_builder(crate::tls::Alpn::Http1)
            .redirect(reqwest::redirect::Policy::none())
            .resolve("origin.test", origin_addr)
            .build()
            .unwrap();
        let client = AcceleratedClient::from_clients(test_client(), hop).unwrap();
        let resolver = two_host_resolver(origin_addr, target_addr);
        let mut notice = Vec::new();
        let resp = client
            .request_safe_to(
                &format!("http://origin.test:{}/start", origin_addr.port()),
                SafeRequestOptions {
                    config: SafeFetchConfig {
                        max_redirects: 1,
                        ..SafeFetchConfig::default()
                    },
                    ..SafeRequestOptions::default()
                },
                resolver.clone(),
                resolver,
                &mut notice,
            )
            .await
            .expect("a refused hop is the answer, not a redirect-limit error");
        assert_eq!(resp.status, StatusCode::FOUND);
        assert_eq!(resp.redirect_count, 1);
        assert!(String::from_utf8(notice).unwrap().contains("not followed"));
        origin_server.await.unwrap();
    }

    /// MIK-11484 OPAQ.2: for a client made from the caller's own clients, the
    /// redirect policy of those clients (here `Policy::none()` on both) does
    /// not decide whether the checked path follows a same-origin redirect: the
    /// checked loop does, within `max_redirects`. Pinned as it is documented
    /// on `follows_redirects`, `from_client` and `from_clients`.
    #[tokio::test]
    async fn a_pair_of_no_redirect_clients_still_gets_a_same_origin_redirect_followed() {
        if environment_proxies_loopback() {
            return;
        }
        let hits = Arc::new(Mutex::new(0_usize));
        let hits_in_server = Arc::clone(&hits);
        let (origin_base, origin_server) = spawn_test_server(2, move |_request| {
            let mut hits = hits_in_server.lock().unwrap();
            *hits += 1;
            if *hits == 1 {
                TestResponse::redirect("/landed")
            } else {
                TestResponse::ok("landed body", "text/plain")
            }
        })
        .await;
        let origin_addr = addr_of(&origin_base);
        let none = || {
            crate::tls::reqwest_builder(crate::tls::Alpn::Http1)
                .redirect(reqwest::redirect::Policy::none())
                .resolve("origin.test", origin_addr)
                .build()
                .unwrap()
        };
        let client = AcceleratedClient::from_clients(none(), none()).unwrap();
        let resolver = two_host_resolver(origin_addr, origin_addr);
        let mut notice = Vec::new();
        let resp = client
            .request_safe_to(
                &format!("http://origin.test:{}/start", origin_addr.port()),
                SafeRequestOptions::default(),
                resolver.clone(),
                resolver,
                &mut notice,
            )
            .await
            .expect("the same-origin hop is followed");
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(resp.redirect_count, 1);
        assert_eq!(resp.text_lossy(), "landed body");
        origin_server.await.unwrap();
    }

    /// The counterpart: with `max_redirects = 0` the same pair of clients
    /// gets the redirect response itself, and the origin sees one request.
    #[tokio::test]
    async fn a_pair_of_no_redirect_clients_follows_none_when_max_redirects_is_zero() {
        if environment_proxies_loopback() {
            return;
        }
        let (origin_base, origin_server) =
            spawn_test_server(1, move |_request| TestResponse::redirect("/landed")).await;
        let origin_addr = addr_of(&origin_base);
        let none = || {
            crate::tls::reqwest_builder(crate::tls::Alpn::Http1)
                .redirect(reqwest::redirect::Policy::none())
                .resolve("origin.test", origin_addr)
                .build()
                .unwrap()
        };
        let client = AcceleratedClient::from_clients(none(), none()).unwrap();
        let resolver = two_host_resolver(origin_addr, origin_addr);
        let mut notice = Vec::new();
        let resp = client
            .request_safe_to(
                &format!("http://origin.test:{}/start", origin_addr.port()),
                SafeRequestOptions {
                    config: SafeFetchConfig {
                        max_redirects: 0,
                        ..SafeFetchConfig::default()
                    },
                    ..SafeRequestOptions::default()
                },
                resolver.clone(),
                resolver,
                &mut notice,
            )
            .await
            .expect("the redirect response is the answer");
        assert_eq!(resp.status, StatusCode::FOUND);
        assert_eq!(resp.redirect_count, 0);
        origin_server.await.unwrap();
    }

    // ─── MIK-11484 OPAQ.1: a `from_client` client is refused on the checked path ──

    /// A client from `from_client` whose supplied `reqwest::Client` goes through
    /// a proxy on this machine; the proxy counts the connections it gets.
    async fn proxied_from_client() -> (
        AcceleratedClient,
        Arc<Mutex<usize>>,
        tokio::task::JoinHandle<()>,
    ) {
        let proxy = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
        let proxy_addr = proxy.local_addr().expect("proxy address");
        let connections = Arc::new(Mutex::new(0_usize));
        let counted = Arc::clone(&connections);
        let accepter = tokio::spawn(async move {
            while let Ok((stream, _)) = proxy.accept().await {
                *counted.lock().unwrap() += 1;
                drop(stream);
            }
        });
        let supplied = crate::tls::reqwest_builder(crate::tls::Alpn::Http1)
            .proxy(reqwest::Proxy::all(format!("http://{proxy_addr}")).expect("proxy url"))
            .build()
            .expect("supplied client");
        (
            AcceleratedClient::from_client(supplied).expect("opaque client"),
            connections,
            accepter,
        )
    }

    /// A request on the checked path through a `from_client` client is refused
    /// with an error that names `from_clients`, and the proxy is never used.
    /// Fails on the base: the constructor's error is not what comes back (the
    /// request meets the loopback refusal first). A malformed URL gets the
    /// same refusal: it comes before the URL is parsed.
    #[tokio::test]
    async fn a_from_client_client_is_refused_on_the_checked_path_naming_from_clients() {
        let (client, connections, accepter) = proxied_from_client().await;
        for url in ["http://127.0.0.1/", "not a url"] {
            let error = client
                .request_safe(url, SafeRequestOptions::default())
                .await
                .expect_err("a from_client client cannot send a checked request");
            assert!(
                format!("{error:#}").contains("from_clients"),
                "{url}: the error does not name from_clients: {error:#}"
            );
        }
        accepter.abort();
        assert_eq!(*connections.lock().unwrap(), 0, "the proxy was used");
    }

    /// The refusal comes before any name lookup: the destination name of a
    /// refused request never reaches the local resolver. Fails on the base
    /// (one lookup).
    #[tokio::test]
    async fn the_from_client_refusal_makes_no_name_lookup() {
        let loopback: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let lookups = crate::ssrf::test_lookup::register(
            "opaque-route.test",
            Duration::from_millis(0),
            vec![loopback],
        );
        let (client, _connections, accepter) = proxied_from_client().await;
        let error = client
            .request_safe("http://opaque-route.test/", SafeRequestOptions::default())
            .await
            .expect_err("refused");
        accepter.abort();
        assert!(format!("{error:#}").contains("from_clients"), "{error:#}");
        assert_eq!(
            lookups.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the destination name was resolved here"
        );
    }

    /// Nor does the first-URL validation run or the hop gate admit anything.
    /// Fails on the base (both run).
    #[tokio::test]
    async fn the_from_client_refusal_comes_before_validation_and_the_hop_gate() {
        let (client, _connections, accepter) = proxied_from_client().await;
        let validated = Arc::new(Mutex::new(0_usize));
        let counted = Arc::clone(&validated);
        let gate = RecordingGate::new(0);
        let error = client
            .request_safe_gated(
                "http://127.0.0.1/",
                SafeRequestOptions::default(),
                move |url: &Url| {
                    *counted.lock().unwrap() += 1;
                    loopback_url_allowed_for_tests(url)
                },
                loopback_redirect_allowed_for_tests,
                &gate,
                ReadBody::Always,
            )
            .await
            .expect_err("refused");
        accepter.abort();
        assert!(format!("{error:#}").contains("from_clients"), "{error:#}");
        assert_eq!(*validated.lock().unwrap(), 0, "the first URL was validated");
        assert!(
            gate.urls().is_empty(),
            "the hop gate was asked: {:?}",
            gate.urls()
        );
    }

    /// The refusal holds through the higher entry points too, not only
    /// `request_safe`: `fetch_safe` and `continue_redirect` both name
    /// `from_clients`. Fails on the base.
    #[tokio::test]
    async fn the_from_client_refusal_holds_through_fetch_safe_and_continue_redirect() {
        let (client, connections, accepter) = proxied_from_client().await;
        let error = client
            .fetch_safe("http://127.0.0.1/", &SafeFetchConfig::default())
            .await
            .expect_err("fetch_safe is refused");
        assert!(format!("{error:#}").contains("from_clients"), "{error:#}");
        let from = Url::parse("http://127.0.0.1/start").unwrap();
        let next = Url::parse("http://127.0.0.1/next").unwrap();
        let error = client
            .continue_redirect(&from, &next, HeaderMap::new(), 3)
            .await
            .expect_err("continue_redirect is refused");
        assert!(format!("{error:#}").contains("from_clients"), "{error:#}");
        accepter.abort();
        assert_eq!(*connections.lock().unwrap(), 0, "the proxy was used");
    }

    #[tokio::test]
    async fn the_notice_is_written_once_on_success_and_once_on_a_failed_later_hop() {
        if environment_proxies_loopback() {
            return;
        }
        // Success: origin redirects to target, which answers.
        let (target_base, target_server) =
            spawn_test_server(1, |_| TestResponse::ok("ok", "text/plain")).await;
        let target_addr = addr_of(&target_base);
        let target_url = format!("http://target.test:{}/final", target_addr.port());
        let (origin_base, origin_server) =
            spawn_test_server(1, move |_| TestResponse::redirect(&target_url)).await;
        let origin_addr = addr_of(&origin_base);
        let resolver = two_host_resolver(origin_addr, target_addr);
        let client = AcceleratedClient::new_http1_only().unwrap();
        let mut notice = Vec::new();
        client
            .request_safe_to(
                &format!("http://origin.test:{}/start", origin_addr.port()),
                SafeRequestOptions {
                    headers: caller_headers(),
                    ..SafeRequestOptions::default()
                },
                resolver.clone(),
                resolver,
                &mut notice,
            )
            .await
            .unwrap();
        let line = String::from_utf8(notice).unwrap();
        assert_eq!(line.lines().count(), 1, "{line}");
        assert!(line.contains("x-api-key"), "{line}");
        assert!(!line.contains("key-123"), "{line}");
        origin_server.await.unwrap();
        target_server.await.unwrap();

        // Failure: the second hop is refused after headers were dropped.
        let (blocked_base, blocked_server) =
            spawn_test_server(1, |_| TestResponse::redirect("http://blocked.test/x")).await;
        let blocked_addr = addr_of(&blocked_base);
        let mid_url = format!("http://target.test:{}/mid", blocked_addr.port());
        let (start_base, start_server) =
            spawn_test_server(1, move |_| TestResponse::redirect(&mid_url)).await;
        let start_addr = addr_of(&start_base);
        let resolver = move |url: &Url| match url.host_str() {
            Some("origin.test") => Ok(start_addr),
            Some("target.test") => Ok(blocked_addr),
            _ => Err(NabError::SsrfBlocked("blocked.test".to_string())),
        };
        let mut notice = Vec::new();
        let result = client
            .request_safe_to(
                &format!("http://origin.test:{}/start", start_addr.port()),
                SafeRequestOptions {
                    headers: caller_headers(),
                    ..SafeRequestOptions::default()
                },
                resolver,
                resolver,
                &mut notice,
            )
            .await;
        assert!(result.is_err());
        let line = String::from_utf8(notice).unwrap();
        assert_eq!(line.lines().count(), 1, "{line}");
        assert!(line.contains("x-api-key"), "{line}");
        start_server.await.unwrap();
        blocked_server.await.unwrap();
    }

    #[test]
    fn a_redirect_that_was_not_followed_says_so_without_names() {
        let refused = DroppedHeaders {
            from: "http://a.test".to_string(),
            to: "http://b.test:8080".to_string(),
            names: Vec::new(),
            followed: false,
        };
        let line = dropped_headers_notice(&[refused]).unwrap();
        assert!(!line.contains('\n'), "{line}");
        assert!(
            line.contains("redirect from http://a.test to http://b.test:8080 was not followed"),
            "{line}"
        );
    }

    #[tokio::test]
    async fn conditional_request_headers_do_not_follow_a_cross_origin_redirect() {
        // Watch registration and polling send these two per request; a
        // validator names a resource at the first origin and means nothing at,
        // and can fingerprint the caller to, the second.
        if environment_proxies_loopback() {
            return;
        }
        let seen = Arc::new(Mutex::new(String::new()));
        let seen_by_target = Arc::clone(&seen);
        let (target_base, target_server) = spawn_test_server(1, move |request| {
            *seen_by_target.lock().unwrap() = request.to_ascii_lowercase();
            TestResponse::ok("fresh", "text/plain")
        })
        .await;
        let target_addr = addr_of(&target_base);
        let target_url = format!("http://target.test:{}/final", target_addr.port());
        let (origin_base, origin_server) = spawn_test_server(1, move |request| {
            let request = request.to_ascii_lowercase();
            assert!(request.contains("if-none-match: \"etag-1\""), "{request}");
            assert!(request.contains("if-modified-since:"), "{request}");
            TestResponse::redirect(&target_url)
        })
        .await;
        let origin_addr = addr_of(&origin_base);

        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::IF_NONE_MATCH,
            "\"etag-1\"".parse().unwrap(),
        );
        headers.insert(
            reqwest::header::IF_MODIFIED_SINCE,
            "Sat, 01 Jan 2028 00:00:00 GMT".parse().unwrap(),
        );
        let resolver = two_host_resolver(origin_addr, target_addr);
        let client = AcceleratedClient::new_http1_only().unwrap();
        let mut notice = Vec::new();
        client
            .request_safe_to(
                &format!("http://origin.test:{}/start", origin_addr.port()),
                SafeRequestOptions {
                    headers,
                    ..SafeRequestOptions::default()
                },
                resolver.clone(),
                resolver,
                &mut notice,
            )
            .await
            .unwrap();

        let request = seen.lock().unwrap().clone();
        assert!(!request.contains("if-none-match"), "{request}");
        assert!(!request.contains("if-modified-since"), "{request}");
        assert!(!request.contains("etag-1"), "{request}");
        let line = String::from_utf8(notice).unwrap();
        assert!(line.contains("if-modified-since, if-none-match"), "{line}");
        origin_server.await.unwrap();
        target_server.await.unwrap();
    }

    #[tokio::test]
    async fn socks_proxy_safe_path_uses_no_redirect_proxy_client() {
        let proxy_seen = Arc::new(Mutex::new(Vec::<u8>::new()));
        let proxy_seen_for_server = Arc::clone(&proxy_seen);
        let proxy_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind proxy probe");
        let proxy_addr = proxy_listener.local_addr().expect("proxy probe address");
        let proxy_server = tokio::spawn(async move {
            let (mut stream, _) = proxy_listener.accept().await.expect("accept proxy probe");
            let mut buffer = [0_u8; 8];
            let read = stream.read(&mut buffer).await.expect("read socks greeting");
            proxy_seen_for_server
                .lock()
                .unwrap()
                .extend_from_slice(&buffer[..read]);
            stream
                .write_all(&[0x05, 0xff])
                .await
                .expect("reject socks greeting");
        });

        let origin_seen = Arc::new(Mutex::new(false));
        let origin_seen_for_server = Arc::clone(&origin_seen);
        let origin_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind origin probe");
        let origin_addr = origin_listener.local_addr().expect("origin probe address");
        let origin_server = tokio::spawn(async move {
            if tokio::time::timeout(Duration::from_millis(250), origin_listener.accept())
                .await
                .is_ok()
            {
                *origin_seen_for_server.lock().unwrap() = true;
            }
        });

        let client =
            AcceleratedClient::with_socks_proxy_url(&format!("socks5h://{proxy_addr}")).unwrap();
        let result = client
            .request_safe_with_validators(
                &format!("http://{origin_addr}/through-proxy"),
                SafeRequestOptions::default(),
                loopback_url_allowed_for_tests,
                loopback_redirect_allowed_for_tests,
            )
            .await;

        assert!(
            result.is_err(),
            "SOCKS probe rejects the handshake, so the request should fail through the proxy"
        );
        proxy_server.await.unwrap();
        origin_server.await.unwrap();

        let proxy_seen = proxy_seen.lock().unwrap().clone();
        assert!(
            proxy_seen.starts_with(&[0x05]),
            "safe request should hit SOCKS proxy, got bytes: {proxy_seen:?}"
        );
        assert!(
            !*origin_seen.lock().unwrap(),
            "safe request bypassed the SOCKS proxy and connected directly to origin"
        );
    }

    /// MIK-11415 PROXY.4: a SOCKS proxy that leaves name resolution to the
    /// client (socks4, socks5) is a route whose answer nab pins; every other
    /// explicit proxy resolves the name itself, as before. RED before: every
    /// explicit proxy is `ResolveHere`, which never pins.
    #[test]
    fn a_client_resolved_socks_proxy_is_pinned() {
        let url = Url::parse("http://pin-class.test/").unwrap();
        for (proxy, pins) in [
            ("socks5://127.0.0.1:1080", true),
            ("socks4://127.0.0.1:1080", true),
            ("socks5h://127.0.0.1:1080", false),
            ("socks4a://127.0.0.1:1080", false),
            ("http://127.0.0.1:3128", false),
            ("https://127.0.0.1:3128", false),
            ("ftp://127.0.0.1:21", false),
            ("not a url", false),
        ] {
            let guard = SsrfGuard::new(SsrfPolicy::deny_all(), &Route::Proxy(proxy.to_owned()));
            assert_eq!(guard.names.pins(&url), pins, "{proxy}: pins");
            assert!(guard.names.resolves_here(&url), "{proxy}: checked here");
        }
    }

    /// MIK-11415 (PR 623 review): an environment proxy that leaves name
    /// resolution to the client (socks4, socks5) is pinned for the URLs it
    /// carries, as an explicit one is; any other proxy resolves the name
    /// itself. A URL `NO_PROXY` exempts is a direct connection, pinned. RED
    /// before: the environment arm never pins a URL the proxy carries.
    #[test]
    fn an_environment_socks_proxy_that_leaves_resolution_to_the_client_pins() {
        use hyper_util::client::proxy::matcher::Matcher;
        let url = Url::parse("http://dest.test/login").unwrap();
        for (proxy, pins) in [
            ("socks5://127.0.0.1:1080", true),
            ("socks4://127.0.0.1:1080", true),
            ("socks5h://127.0.0.1:1080", false),
            ("socks4a://127.0.0.1:1080", false),
            ("http://127.0.0.1:3128", false),
            ("https://127.0.0.1:3128", false),
        ] {
            let names = NameCheck::Environment(Arc::new(Matcher::builder().all(proxy).build()));
            assert_eq!(names.pins(&url), pins, "{proxy}");
            assert!(names.resolves_here(&url), "{proxy}: checked here");
        }
        let exempt = NameCheck::Environment(Arc::new(
            Matcher::builder()
                .all("http://127.0.0.1:3128")
                .no("dest.test")
                .build(),
        ));
        assert!(exempt.pins(&url), "NO_PROXY: a direct connection");
        assert!(!exempt.resolves_here(&url));
    }

    /// A name this machine must resolve (a `socks5://` proxy leaves that to
    /// the client) and cannot fails closed on the credential path, as it
    /// always did. Through a proxy that resolves names itself the name is
    /// never looked up here, so it cannot fail here
    /// (`proxy_lookup_tests`). GUARD.
    #[tokio::test]
    async fn a_credential_request_for_an_unresolvable_client_resolved_name_is_refused() {
        crate::ssrf::test_lookup::register("no-answer.test", Duration::ZERO, Vec::new());
        let client = AcceleratedClient::new_guarded(
            SsrfPolicy::deny_all(),
            Redirects::NoFollow,
            &Route::Proxy("socks5://127.0.0.1:1".to_owned()),
        )
        .unwrap();
        let url = Url::parse("http://no-answer.test/login").unwrap();
        assert!(client.credential_client(&url).await.is_err());
    }

    /// A SOCKS4 or SOCKS5 listener that records the destination the client
    /// asks for, then refuses the connection. `None` when nothing connected.
    pub(super) async fn recording_socks_listener() -> (SocketAddr, JoinHandle<Option<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind socks");
        let addr = listener.local_addr().expect("socks address");
        let task = tokio::spawn(async move {
            let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .ok()?
                .ok()?;
            let mut version = [0_u8; 1];
            stream.read_exact(&mut version).await.ok()?;
            if version[0] == 0x04 {
                // SOCKS4: command, port, address, then a NUL-ended user id.
                let mut fixed = [0_u8; 7];
                stream.read_exact(&mut fixed).await.ok()?;
                let mut byte = [0_u8; 1];
                while stream.read_exact(&mut byte).await.is_ok() && byte[0] != 0 {}
                // SOCKS4a: an address of the form 0.0.0.x tells the proxy to
                // look up the NUL-ended name sent after the user id.
                let mut named = String::new();
                if fixed[3..6] == [0, 0, 0] && fixed[6] != 0 {
                    while stream.read_exact(&mut byte).await.is_ok() && byte[0] != 0 {
                        named.push(char::from(byte[0]));
                    }
                }
                let _ = stream.write_all(&[0x00, 0x5b, 0, 0, 0, 0, 0, 0]).await;
                if !named.is_empty() {
                    return Some(format!(
                        "{named}:{}",
                        u16::from_be_bytes([fixed[1], fixed[2]])
                    ));
                }
                let host = std::net::Ipv4Addr::new(fixed[3], fixed[4], fixed[5], fixed[6]);
                return Some(format!(
                    "{host}:{}",
                    u16::from_be_bytes([fixed[1], fixed[2]])
                ));
            }
            let mut greeting = [0_u8; 2];
            stream.read_exact(&mut greeting).await.ok()?;
            stream.write_all(&[0x05, 0x00]).await.ok()?;
            let mut head = [0_u8; 4];
            stream.read_exact(&mut head).await.ok()?;
            let host = match head[3] {
                0x01 => {
                    let mut ip = [0_u8; 4];
                    stream.read_exact(&mut ip).await.ok()?;
                    std::net::Ipv4Addr::from(ip).to_string()
                }
                0x03 => {
                    let mut len = [0_u8; 1];
                    stream.read_exact(&mut len).await.ok()?;
                    let mut name = vec![0_u8; usize::from(len[0])];
                    stream.read_exact(&mut name).await.ok()?;
                    String::from_utf8(name).ok()?
                }
                _ => return None,
            };
            let mut port = [0_u8; 2];
            stream.read_exact(&mut port).await.ok()?;
            let _ = stream
                .write_all(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            Some(format!("{host}:{}", u16::from_be_bytes(port)))
        });
        (addr, task)
    }

    /// A credential request through a client-resolved SOCKS proxy goes to the
    /// address nab approved, and the name is looked up once.
    async fn assert_socks_credential_is_pinned(scheme: &str, host: &str) {
        let approved = std::net::IpAddr::V4(std::net::Ipv4Addr::new(93, 184, 216, 34));
        let lookups = crate::ssrf::test_lookup::register(host, Duration::ZERO, vec![approved]);
        let (socks, seen) = recording_socks_listener().await;
        let client = AcceleratedClient::new_guarded(
            SsrfPolicy::deny_all(),
            Redirects::NoFollow,
            &Route::Proxy(format!("{scheme}://{socks}")),
        )
        .unwrap();
        let url = Url::parse(&format!("http://{host}/login")).unwrap();
        let credential = client
            .credential_client(&url)
            .await
            .unwrap()
            .expect("a credential client");
        let _ = credential.post(url.as_str()).body("x").send().await;
        assert_eq!(
            seen.await.unwrap().as_deref(),
            Some("93.184.216.34:80"),
            "{scheme}"
        );
        assert_eq!(
            lookups.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{scheme}: one lookup"
        );
    }

    /// MIK-11415 PROXY.4: a credential request through a client-resolved SOCKS
    /// proxy (socks5, socks4) is pinned.
    #[tokio::test]
    async fn a_credential_request_through_a_client_resolved_socks_proxy_is_pinned() {
        assert_socks_credential_is_pinned("socks5", "pin-socks5.test").await;
        assert_socks_credential_is_pinned("socks4", "pin-socks4.test").await;
    }

    // ─── MIK-11415 PROXY.2: a redirect callback looks up no name a resolving proxy carries ───

    /// An http proxy fixture that takes exactly two requests, in order: the
    /// first must be for `http://start.test/` and is answered with a redirect
    /// to `location`; the second must be for `location` and is answered 200
    /// "landed". Any other request gets a 400 "unexpected request", so a test
    /// cannot pass without the redirect having been followed.
    async fn redirecting_proxy(location: String) -> (String, JoinHandle<()>) {
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        spawn_test_server(2, move |request| {
            let turn = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let first = request.starts_with("GET http://start.test/ HTTP/1.1\r\n");
            let second = request.starts_with(&format!("GET {location} HTTP/1.1\r\n"));
            match (turn, first, second) {
                (0, true, _) => TestResponse::redirect(&location),
                (1, _, true) => TestResponse::ok("landed", "text/plain"),
                _ => TestResponse::ok("unexpected request", "text/plain"),
            }
        })
        .await
    }

    fn public_answer() -> std::net::IpAddr {
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(93, 184, 216, 34))
    }

    /// Sends `http://start.test/` through `build`'s client over the redirecting
    /// proxy. The redirect to `host` must be followed (final answer "landed")
    /// and the redirect callback must not have looked `host` up.
    async fn followed_without_lookup(
        host: &'static str,
        build: impl FnOnce(String) -> reqwest::Client,
    ) {
        let lookups =
            crate::ssrf::test_lookup::register(host, Duration::ZERO, vec![public_answer()]);
        let (proxy, server) = redirecting_proxy(format!("http://{host}/landing")).await;
        let client = build(proxy);
        let outcome = client.get("http://start.test/").send().await;
        let body = match outcome {
            Ok(response) => response.text().await.unwrap_or_default(),
            Err(error) => format!("error: {}", error_chain(&error)),
        };
        server.abort();
        assert_eq!(body, "landed", "{host}: the redirect was not followed");
        assert_eq!(
            lookups.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "{host}: the redirect callback looked the name up"
        );
    }

    /// The follow client and the negotiating client (the clients `spec.follow`
    /// builds, MIK-11415 PROXY.2).
    #[tokio::test]
    async fn a_redirect_on_a_name_a_resolving_proxy_carries_makes_no_lookup_follow_clients() {
        followed_without_lookup("cb-follow.test", |proxy| {
            AcceleratedClient::new_guarded(
                SsrfPolicy::deny_all(),
                Redirects::Follow,
                &Route::Proxy(proxy),
            )
            .unwrap()
            .inner()
            .clone()
        })
        .await;
    }

    /// The `guarded` and `guarded_refusing_downgrade` builders: what the native
    /// HLS reader (both of its clients) and the HTTP/3 probe build.
    #[tokio::test]
    async fn a_redirect_on_a_name_a_resolving_proxy_carries_makes_no_lookup_guarded_builders() {
        for (host, refusing) in [("cb-guarded.test", false), ("cb-guarded-cookie.test", true)] {
            followed_without_lookup(host, |proxy| {
                let guard = SsrfGuard::new(SsrfPolicy::deny_all(), &Route::Proxy(proxy.clone()));
                let builder = crate::tls::reqwest_builder(crate::tls::Alpn::Http1)
                    .proxy(reqwest::Proxy::all(proxy).expect("proxy url"));
                let builder = if refusing {
                    guard.guarded_refusing_downgrade(builder, 10)
                } else {
                    guard.guarded(builder, 10)
                };
                builder.build().expect("client")
            })
            .await;
        }
    }

    /// MIK-11415 PROXY.9: the first-URL check looks a name up on this machine
    /// only where the client resolves it (a direct route, socks4, socks5), the
    /// same rule the redirect callback follows. Where a proxy resolves the
    /// name (http, https, socks5h, socks4a) the lookup decides nothing, so the
    /// check is scheme and IP literal only.
    #[test]
    #[allow(clippy::disallowed_methods, reason = "tests check_url itself")]
    fn the_first_url_check_looks_a_name_up_only_where_the_client_resolves_it() {
        use std::sync::atomic::Ordering::SeqCst;
        let private = std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 8));
        for (index, (proxy, looks_up)) in [
            ("http://127.0.0.1:3128", false),
            ("https://127.0.0.1:3128", false),
            ("socks5h://127.0.0.1:1080", false),
            ("socks4a://127.0.0.1:1080", false),
            ("socks5://127.0.0.1:1080", true),
            ("socks4://127.0.0.1:1080", true),
        ]
        .into_iter()
        .enumerate()
        {
            let client = AcceleratedClient::new_guarded(
                SsrfPolicy::deny_all(),
                Redirects::NoFollow,
                &Route::Proxy(proxy.to_owned()),
            )
            .expect("a guarded client");
            let public = format!("first-url-public-{index}.test");
            let denied = format!("first-url-private-{index}.test");
            let public_lookups =
                crate::ssrf::test_lookup::register(&public, Duration::ZERO, vec![public_answer()]);
            let denied_lookups =
                crate::ssrf::test_lookup::register(&denied, Duration::ZERO, vec![private]);
            let allowed = client.check_url(&format!("http://{public}/"));
            let refused = client.check_url(&format!("http://{denied}/"));
            assert!(allowed.is_ok(), "{proxy}: a public answer is allowed");
            assert_eq!(
                refused.is_err(),
                looks_up,
                "{proxy}: a private answer is refused only where the name is looked up"
            );
            let looked = usize::from(looks_up);
            assert_eq!(
                public_lookups.load(SeqCst),
                looked,
                "{proxy}: public lookups"
            );
            assert_eq!(
                denied_lookups.load(SeqCst),
                looked,
                "{proxy}: private lookups"
            );
            for literal in ["http://169.254.169.254/", "file:///etc/passwd"] {
                assert!(
                    client.check_url(literal).is_err(),
                    "{proxy}: {literal} must be refused"
                );
            }
        }
    }

    /// A guard whose resolver exempts the name `proxy.lan` (a configured
    /// proxy's host), on a route where nab would look a carried name up.
    fn guard_with_exempt_proxy_name() -> SsrfGuard {
        SsrfGuard::exempting_for_test(&["proxy.lan"])
    }

    /// MIK-11415 PROXY.11(a) and panel clause (ii): a first URL or a redirect
    /// hop named like a configured proxy is refused, whatever the letter case
    /// or a trailing dot, and without a lookup. The resolver exempts that name
    /// from the address policy at dial, so a destination named like the proxy
    /// would inherit the exemption. Other names, including ones that only
    /// contain it, are not touched.
    #[test]
    fn a_first_url_or_hop_named_like_a_configured_proxy_is_refused() {
        use std::sync::atomic::Ordering::SeqCst;
        let guard = guard_with_exempt_proxy_name();
        let lookups =
            crate::ssrf::test_lookup::register("proxy.lan", Duration::ZERO, vec![public_answer()]);
        for named in [
            "http://proxy.lan/",
            "http://PROXY.LAN/x",
            "http://proxy.lan./",
            "https://Proxy.Lan:8443/",
        ] {
            let url = Url::parse(named).unwrap();
            let error = guard
                .check_hop(&url)
                .expect_err(&format!("{named} is a proxy's name"));
            assert!(
                error.to_string().contains("name of a configured proxy"),
                "{named}: {error}"
            );
        }
        assert_eq!(lookups.load(SeqCst), 0, "a refused name is not looked up");
        for other in [
            "http://other.lan/",
            "http://xproxy.lan/",
            "http://proxy.lan.example/",
        ] {
            crate::ssrf::test_lookup::register(
                other.trim_start_matches("http://").trim_end_matches('/'),
                Duration::ZERO,
                vec![public_answer()],
            );
            let url = Url::parse(other).unwrap();
            assert!(guard.check_hop(&url).is_ok(), "{other}");
        }
    }

    /// The plain checked request (`request_safe`, no approval of its own)
    /// refuses a proxy's own name in the same shared loop, in either letter
    /// case and with a trailing dot, before any lookup.
    #[tokio::test]
    async fn request_safe_refuses_a_proxy_name_before_any_lookup() {
        use std::sync::atomic::Ordering::SeqCst;
        let client = AcceleratedClient::new_guarded_exempting_for_test(&["proxy.lan"])
            .expect("a guarded client");
        let lookups =
            crate::ssrf::test_lookup::register("proxy.lan", Duration::ZERO, vec![public_answer()]);
        for named in ["http://proxy.lan/", "http://PROXY.lan./x"] {
            let error = client
                .request_safe(named, SafeRequestOptions::default())
                .await
                .expect_err(named);
            assert_proxy_name_refused(&error);
        }
        assert_eq!(lookups.load(SeqCst), 0, "a refused name is not looked up");
    }

    /// A guarded client for the checked-read tests: a proxy's own name is
    /// exempt at dial (`proxy.lan`), the name resolves to a public address (so
    /// only the refusal can stop it), and its credential approval is a
    /// fixture's, the route a named session's reads and continuations take.
    fn approver_client() -> (AcceleratedClient, Arc<std::sync::atomic::AtomicUsize>) {
        let client = AcceleratedClient::new_guarded_exempting_for_test(&["proxy.lan"])
            .expect("a guarded client")
            .admitting_fixture_hops();
        let lookups =
            crate::ssrf::test_lookup::register("proxy.lan", Duration::ZERO, vec![public_answer()]);
        (client, lookups)
    }

    fn assert_proxy_name_refused(error: &anyhow::Error) {
        assert!(
            format!("{error:#}").contains("name of a configured proxy"),
            "{error:#}"
        );
    }

    /// The shared checked loop refuses a proxy's own name on a client that has
    /// an approval of its own, before any lookup: a guarded site read.
    #[tokio::test]
    async fn a_checked_read_refuses_a_proxy_name_before_any_lookup() {
        use std::sync::atomic::Ordering::SeqCst;
        let (client, lookups) = approver_client();
        let error = client
            .get_checked("http://PROXY.lan./x", HeaderMap::new())
            .await
            .expect_err("a proxy's own name is refused");
        assert_proxy_name_refused(&error);
        assert_eq!(lookups.load(SeqCst), 0, "a refused name is not looked up");
    }

    /// The same on a credentialed redirect continuation.
    #[tokio::test]
    async fn a_credentialed_continuation_refuses_a_proxy_name_before_any_lookup() {
        use std::sync::atomic::Ordering::SeqCst;
        let (client, lookups) = approver_client();
        let from = Url::parse("http://127.0.0.1:9/start").unwrap();
        let next = Url::parse("http://proxy.lan/x").unwrap();
        let error = client
            .continue_redirect(&from, &next, HeaderMap::new(), 3)
            .await
            .expect_err("a proxy's own name is refused");
        assert_proxy_name_refused(&error);
        assert_eq!(lookups.load(SeqCst), 0, "a refused name is not looked up");
    }

    /// A redirect hop to a proxy's own name is refused by the same loop.
    #[tokio::test]
    async fn a_redirect_hop_to_a_proxy_name_is_refused_before_any_lookup() {
        use std::sync::atomic::Ordering::SeqCst;
        let (client, lookups) = approver_client();
        let (base, server) =
            spawn_test_server(1, |_| TestResponse::redirect("http://proxy.lan/x")).await;
        let error = client
            .get_checked(&format!("{base}/start"), HeaderMap::new())
            .await
            .expect_err("the hop is refused");
        server.abort();
        assert_proxy_name_refused(&error);
        assert_eq!(lookups.load(SeqCst), 0, "a refused name is not looked up");
    }

    /// A named session's client: its guard exempts the proxy name
    /// `proxy.lan`, which resolves to a public address (so only a refusal can
    /// stop it).
    fn session_client() -> (AcceleratedClient, Arc<std::sync::atomic::AtomicUsize>) {
        let entry = crate::session::build_transient_entry(None, None).expect("a transient session");
        let client = AcceleratedClient::from_test_session_exempting(&entry, &["proxy.lan"])
            .expect("a session client");
        let lookups =
            crate::ssrf::test_lookup::register("proxy.lan", Duration::ZERO, vec![public_answer()]);
        (client, lookups)
    }

    /// Only a client nab built with a transport spec has a jar of its own to
    /// hand the hops of a site rule read: a named session's client and a client
    /// passed in keep the paths they had (MIK-11415 PROXY.22).
    #[test]
    fn a_session_client_and_a_supplied_client_have_no_jar_of_their_own() {
        let (session, _) = session_client();
        assert!(session.own_jar.is_none());
        let supplied = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .build()
            .expect("a client");
        let supplied = AcceleratedClient::from_client(supplied).expect("a client");
        assert!(supplied.own_jar.is_none());
        assert!(
            AcceleratedClient::new()
                .expect("a client")
                .own_jar
                .is_some()
        );
    }

    /// The jar a site rule read now sends every hop with spans http and https,
    /// so it must withhold a `Secure` cookie from an http address: its own
    /// rule, in `cookie_store` 0.22.1 (`src/cookie.rs:136` and
    /// `src/cookie_store.rs:229`).
    /// A loopback fixture cannot serve https, so the downgrade of a whole chain
    /// is not run end to end; this pins the rule on the very jar the chain uses.
    #[test]
    fn the_jar_of_a_rule_read_withholds_a_secure_cookie_from_http() {
        use reqwest::cookie::CookieStore;
        let jar = AcceleratedClient::new()
            .expect("a client")
            .own_jar
            .expect("a jar of its own");
        let https = Url::parse("https://secure.example.test/a").expect("a URL");
        let http = Url::parse("http://secure.example.test/a").expect("a URL");
        jar.add_cookie_str("s=1; Secure; Path=/", &https);
        assert!(jar.cookies(&https).is_some(), "the cookie was not stored");
        assert!(jar.cookies(&http).is_none(), "a Secure cookie reached http");
    }

    /// The guard of MIK-11536 sits at the one place a jar is handed to a hop
    /// client (`build_as`), so the client's own jar, which a site rule read
    /// sends every hop with, is guarded too: a `Set-Cookie` whose `Domain` is a
    /// public suffix never reaches it, and a cookie of the host with a `Path`
    /// is kept and chosen by path. A public-suffix host name cannot be reached
    /// on loopback, so a local server answers as the explicit HTTP proxy of a
    /// client built the way the loop builds a hop client, and the request goes
    /// to `shop.example.co.uk`. This exercises the builder, not the whole chain.
    #[tokio::test]
    async fn a_jar_given_to_a_hop_client_refuses_a_public_suffix_cookie() {
        use reqwest::cookie::CookieStore;
        let (port, _seen) = crate::test_loopback::serve_with(|_| {
            let fields =
                "Set-Cookie: sid=1; Domain=co.uk; Path=/\r\nSet-Cookie: host=2; Path=/a\r\n";
            crate::test_loopback::http_reply("200 OK", fields, b"ok")
        });
        let proxy = format!("http://127.0.0.1:{port}");
        let spec = TransportSpec::new(
            random_profile().to_headers(),
            TransportMode::Http2Adaptive,
            explicit_snapshot(&proxy).expect("a snapshot"),
        )
        .via_proxy(&proxy);
        let jar = new_jar();
        let client = spec
            .build(
                reqwest::redirect::Policy::none(),
                Some(Arc::clone(&jar)),
                None,
            )
            .expect("a client");
        let answer = client
            .get("http://shop.example.co.uk/a/x")
            .send()
            .await
            .expect("the proxy answers");
        assert!(answer.status().is_success());
        let held = |path: &str| -> String {
            let url = Url::parse(&format!("http://shop.example.co.uk{path}")).expect("a URL");
            jar.cookies(&url)
                .and_then(|value| value.to_str().ok().map(str::to_owned))
                .unwrap_or_default()
        };
        assert!(
            !held("/a/x").contains("sid="),
            "a public-suffix cookie got in"
        );
        assert!(held("/a/x").contains("host=2"), "the host cookie was lost");
        assert!(!held("/b").contains("host=2"), "sent outside its path");
    }

    /// A named session has a guard of its own on the client, so `check_url`
    /// and the checked read refuse a proxy's name, with no lookup.
    #[tokio::test]
    #[allow(clippy::disallowed_methods, reason = "tests check_url itself")]
    async fn a_named_session_refuses_a_proxy_name_before_any_lookup() {
        use std::sync::atomic::Ordering::SeqCst;
        let (client, lookups) = session_client();
        let error = client
            .check_url("http://PROXY.lan./x")
            .expect_err("check_url refuses it");
        assert_proxy_name_refused(&error);
        let error = client
            .get_checked("http://proxy.lan/x", HeaderMap::new())
            .await
            .expect_err("the checked read refuses it");
        assert_proxy_name_refused(&error);
        assert_eq!(lookups.load(SeqCst), 0, "a refused name is not looked up");
    }

    /// The same for a credentialed continuation and a credential client of a
    /// named session.
    #[tokio::test]
    async fn a_named_session_continuation_and_credential_client_refuse_a_proxy_name() {
        use std::sync::atomic::Ordering::SeqCst;
        let (client, lookups) = session_client();
        let from = Url::parse("http://127.0.0.1:9/start").unwrap();
        let next = Url::parse("http://proxy.lan/x").unwrap();
        let error = client
            .continue_redirect(&from, &next, HeaderMap::new(), 3)
            .await
            .expect_err("the continuation refuses it");
        assert_proxy_name_refused(&error);
        let error = client
            .credential_client(&next)
            .await
            .expect_err("the credential client refuses it");
        assert_proxy_name_refused(&error);
        assert_eq!(lookups.load(SeqCst), 0, "a refused name is not looked up");
    }

    /// The negotiating credential client, entered directly, refuses before any
    /// lookup too.
    #[tokio::test]
    async fn the_negotiating_credential_client_refuses_a_proxy_name_before_any_lookup() {
        use std::sync::atomic::Ordering::SeqCst;
        let (client, lookups) = approver_client();
        let next = Url::parse("http://proxy.lan/x").unwrap();
        let error = client
            .negotiating_credential_client(&next)
            .await
            .expect_err("the negotiating client refuses it");
        assert_proxy_name_refused(&error);
        assert_eq!(lookups.load(SeqCst), 0, "a refused name is not looked up");
    }

    /// Clients with no guard (a plain one, one made from supplied clients)
    /// have no proxy name to refuse and never do.
    #[test]
    fn a_client_with_no_guard_never_refuses_a_name() {
        let plain = AcceleratedClient::new().expect("a plain client");
        assert!(plain.refuse_proxy_name("http://proxy.lan/").is_ok());
        let supplied = || {
            crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
                .build()
                .expect("a supplied client")
        };
        let clients = AcceleratedClient::from_clients(supplied(), supplied()).expect("a client");
        assert!(clients.refuse_proxy_name("http://proxy.lan/").is_ok());
    }

    /// The negotiating credential client's one preflight is the hop admission:
    /// an allowed name is looked up once, not once by `check_url` and again by
    /// the approval. The client goes through an explicit `socks5://` proxy, so
    /// it resolves names here and a restored `check_url` would look the name up
    /// a second time.
    #[tokio::test]
    async fn the_negotiating_credential_client_looks_an_allowed_name_up_once() {
        use std::sync::atomic::Ordering::SeqCst;
        let client = AcceleratedClient::new_guarded(
            SsrfPolicy::deny_all(),
            Redirects::Follow,
            &Route::Proxy("socks5://127.0.0.1:9".to_owned()),
        )
        .expect("a guarded client over a socks5 proxy");
        let lookups = crate::ssrf::test_lookup::register(
            "allowed.lan",
            Duration::ZERO,
            vec![public_answer()],
        );
        let url = Url::parse("http://allowed.lan/x").unwrap();
        client
            .negotiating_credential_client(&url)
            .await
            .expect("an allowed name passes");
        assert_eq!(lookups.load(SeqCst), 1, "one lookup, by the hop admission");
    }

    /// `check_url` on a named session applies the session's address policy: a
    /// private address is refused with the SSRF refusal, a public one passes.
    #[test]
    #[allow(clippy::disallowed_methods, reason = "tests check_url itself")]
    fn check_url_on_a_named_session_applies_its_policy() {
        let entry = crate::session::build_transient_entry(None, None).expect("a transient session");
        let client =
            AcceleratedClient::from_test_session_denying_private(&entry).expect("a session client");
        let error = client
            .check_url("http://10.0.0.5/x")
            .expect_err("a private address is refused");
        assert!(
            matches!(
                error.downcast_ref::<crate::error::NabError>(),
                Some(crate::error::NabError::SsrfBlocked(_))
            ),
            "not the SSRF refusal: {error:#}"
        );
        assert!(client.check_url("http://93.184.216.34/x").is_ok());
    }

    /// Code that sends on `inner()` without `check_url` (the site rule
    /// providers) refuses a proxy's name through the client; a client built
    /// without a guard never refuses.
    #[test]
    fn a_client_refuses_a_proxy_name_for_raw_sends() {
        let client = AcceleratedClient::new_guarded_exempting_for_test(&["proxy.lan"])
            .expect("a guarded client");
        assert!(client.refuse_proxy_name("http://PROXY.lan./x").is_err());
        assert!(client.refuse_proxy_name("http://other.lan/").is_ok());
        assert!(client.refuse_proxy_name("not a url").is_err());
        let plain = AcceleratedClient::new().expect("a plain client");
        assert!(plain.refuse_proxy_name("http://proxy.lan/").is_ok());
    }

    /// The invariant the refusal rests on: the resolver's exemption is exactly
    /// as narrow as it was (the name as configured, any letter case), so
    /// refusing a proxy-like name more widely never exempts a new one. A
    /// trailing-dot spelling is still vetted by the resolver, and refused as
    /// a hop above.
    #[tokio::test]
    async fn the_resolver_exemption_stays_exact() {
        use reqwest::dns::Resolve;
        let private = sock("10.0.0.9:0");
        let policy = SsrfPolicy::deny_all();
        let lookup: GuardLookup = Arc::new(move |_| vec![private]);
        let resolver = SsrfResolver {
            policy,
            exempt: vec!["proxy.lan".to_owned()],
            lookup: Some(lookup),
            admit: Vec::new(),
        };
        for (name, exempt) in [
            ("proxy.lan", true),
            ("PROXY.LAN", true),
            ("proxy.lan.", false),
            ("xproxy.lan", false),
            ("proxy.lan.example", false),
        ] {
            let found = resolver
                .resolve(name.parse().expect("a name"))
                .await
                .map(Iterator::collect::<Vec<_>>);
            assert_eq!(found.is_ok(), exempt, "{name}: exempt from the policy");
        }
    }

    /// The callback check looks a name up only where the client resolves it
    /// (socks4, socks5); where the proxy resolves it (http, https, socks5h,
    /// socks4a) it checks scheme and IP literal only. A private literal and a
    /// `file:` URL are refused on every route.
    #[test]
    fn the_callback_looks_a_name_up_only_where_the_client_resolves_it() {
        use std::sync::atomic::Ordering::SeqCst;
        let private = std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 7));
        for (index, (proxy, looks_up)) in [
            ("http://127.0.0.1:3128", false),
            ("https://127.0.0.1:3128", false),
            ("socks5h://127.0.0.1:1080", false),
            ("socks4a://127.0.0.1:1080", false),
            ("socks5://127.0.0.1:1080", true),
            ("socks4://127.0.0.1:1080", true),
        ]
        .into_iter()
        .enumerate()
        {
            let guard = SsrfGuard::new(SsrfPolicy::deny_all(), &Route::Proxy(proxy.to_owned()));
            let public = format!("cb-unit-public-{index}.test");
            let denied = format!("cb-unit-private-{index}.test");
            let public_lookups =
                crate::ssrf::test_lookup::register(&public, Duration::ZERO, vec![public_answer()]);
            let denied_lookups =
                crate::ssrf::test_lookup::register(&denied, Duration::ZERO, vec![private]);
            let allowed = guard.check_hop(&Url::parse(&format!("http://{public}/")).unwrap());
            let refused = guard.check_hop(&Url::parse(&format!("http://{denied}/")).unwrap());
            assert!(allowed.is_ok(), "{proxy}: a public answer is allowed");
            assert_eq!(
                refused.is_err(),
                looks_up,
                "{proxy}: a private answer is refused only where the name is looked up"
            );
            let looked = usize::from(looks_up);
            assert_eq!(
                public_lookups.load(SeqCst),
                looked,
                "{proxy}: lookups of the public name"
            );
            assert_eq!(
                denied_lookups.load(SeqCst),
                looked,
                "{proxy}: lookups of the private name"
            );
            for literal in [
                "http://169.254.169.254/",
                "http://127.0.0.1:9/",
                "file:///etc/passwd",
            ] {
                assert!(
                    guard.check_hop(&Url::parse(literal).unwrap()).is_err(),
                    "{proxy}: {literal} must be refused"
                );
            }
        }
    }

    /// The environment arm: a name the matcher sends to a resolving proxy is
    /// not looked up in the callback; one sent to a client-resolved socks proxy
    /// is; a `NO_PROXY` name is left to the guard resolver at dial.
    #[test]
    fn the_callback_follows_the_environment_proxy_that_carries_the_name() {
        use hyper_util::client::proxy::matcher::Matcher;
        use std::sync::atomic::Ordering::SeqCst;
        for (index, (proxy, looks_up)) in [
            ("http://127.0.0.1:3128", false),
            ("socks5h://127.0.0.1:1080", false),
            ("socks5://127.0.0.1:1080", true),
            ("socks4://127.0.0.1:1080", true),
        ]
        .into_iter()
        .enumerate()
        {
            let mut guard = SsrfGuard::new(SsrfPolicy::deny_all(), &Route::Direct);
            guard.names = NameCheck::Environment(Arc::new(
                Matcher::builder()
                    .all(proxy)
                    .no("cb-env-direct.test")
                    .build(),
            ));
            let carried = format!("cb-env-carried-{index}.test");
            let carried_lookups =
                crate::ssrf::test_lookup::register(&carried, Duration::ZERO, vec![public_answer()]);
            let direct_lookups = crate::ssrf::test_lookup::register(
                "cb-env-direct.test",
                Duration::ZERO,
                vec![public_answer()],
            );
            guard
                .check_hop(&Url::parse(&format!("http://{carried}/")).unwrap())
                .expect("a public answer is allowed");
            guard
                .check_hop(&Url::parse("http://cb-env-direct.test/").unwrap())
                .expect("a NO_PROXY name passes the callback");
            assert_eq!(
                carried_lookups.load(SeqCst),
                usize::from(looks_up),
                "{proxy}: lookups of the carried name"
            );
            assert_eq!(
                direct_lookups.load(SeqCst),
                0,
                "{proxy}: a NO_PROXY name is never looked up in the callback"
            );
        }
    }

    /// The first credential request looks the name of a client-resolved
    /// SOCKS URL up off the runtime thread. While the gate holds that lookup,
    /// the one runtime worker still beats, and after the release the call succeeds.
    /// A failing run cannot hang: every wait is bounded.
    async fn assert_credential_lookup_does_not_block(host: &str) {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let approved = std::net::IpAddr::V4(std::net::Ipv4Addr::new(93, 184, 216, 34));
        let gate = crate::ssrf::test_lookup::register_gated(host, vec![approved]);
        let client = AcceleratedClient::new_guarded(
            SsrfPolicy::deny_all(),
            Redirects::NoFollow,
            &Route::Proxy("socks5://127.0.0.1:1".to_owned()),
        )
        .unwrap();
        let url = Url::parse(&format!("http://{host}/login")).unwrap();
        let ticks = Arc::new(AtomicUsize::new(0));
        let beat = {
            let ticks = Arc::clone(&ticks);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    ticks.fetch_add(1, SeqCst);
                }
            })
        };
        let call =
            tokio::spawn(async move { client.credential_client(&url).await.map(|c| c.is_some()) });
        let release = {
            let (gate, ticks) = (gate.clone(), Arc::clone(&ticks));
            std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                while !gate.started() && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let at_start = ticks.load(SeqCst);
                std::thread::sleep(Duration::from_millis(300));
                let while_held = ticks.load(SeqCst) - at_start;
                gate.release();
                (gate.started(), while_held)
            })
        };
        let result = call.await.unwrap();
        beat.abort();
        let (started, while_held) = release.join().unwrap();
        assert!(started, "the lookup never started");
        assert!(
            while_held >= 10,
            "the runtime stalled while the lookup was held: {while_held} heartbeats in 300 ms"
        );
        assert!(result.unwrap(), "a credential client after the release");
    }

    /// A `request_safe` hop through a client-resolved SOCKS proxy goes to the
    /// address nab approved, and the name is looked up once (the fetch half of
    /// MIK-11415 PROXY.4; the credential half is above).
    async fn assert_socks_fetch_is_pinned(scheme: &str, host: &str) {
        let lookups =
            crate::ssrf::test_lookup::register(host, Duration::ZERO, vec![public_answer()]);
        let (socks, seen) = recording_socks_listener().await;
        let client = AcceleratedClient::new_guarded(
            SsrfPolicy::deny_all(),
            Redirects::NoFollow,
            &Route::Proxy(format!("{scheme}://{socks}")),
        )
        .unwrap();
        let _ = client
            .request_safe(
                &format!("http://{host}/page"),
                SafeRequestOptions::default(),
            )
            .await;
        assert_eq!(
            seen.await.unwrap().as_deref(),
            Some("93.184.216.34:80"),
            "{scheme}: the destination the proxy was asked for"
        );
        assert_eq!(
            lookups.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{scheme}: one lookup"
        );
    }

    #[tokio::test]
    async fn a_checked_fetch_through_a_client_resolved_socks_proxy_is_pinned() {
        assert_socks_fetch_is_pinned("socks5", "pin-fetch-socks5.test").await;
        assert_socks_fetch_is_pinned("socks4", "pin-fetch-socks4.test").await;
    }

    /// One redirect chain crosses from a proxy-carried name to a `NO_PROXY`
    /// name: the callback looks neither up, and the guard resolver refuses the
    /// direct hop at dial because its answer is private.
    #[tokio::test]
    async fn a_no_proxy_redirect_hop_is_vetted_by_the_guard_resolver_at_dial() {
        use hyper_util::client::proxy::matcher::Matcher;
        let (proxy, server) = redirecting_proxy("http://cb-noproxy.test/landing".to_owned()).await;
        let private: SocketAddr = "10.0.0.9:80".parse().unwrap();
        let callback_lookups = crate::ssrf::test_lookup::register(
            "cb-noproxy.test",
            Duration::ZERO,
            vec![private.ip()],
        );
        let dial_lookups = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&dial_lookups);
        let lookup: GuardLookup = Arc::new(move |host: &str| {
            if host == "cb-noproxy.test" {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                vec![private]
            } else {
                Vec::new()
            }
        });
        let mut guard = SsrfGuard::new(SsrfPolicy::deny_all(), &Route::Direct);
        guard.names = NameCheck::Environment(Arc::new(
            Matcher::builder()
                .all(proxy.as_str())
                .no("cb-noproxy.test")
                .build(),
        ));
        guard.resolver = Arc::new(SsrfResolver {
            policy: SsrfPolicy::deny_all(),
            exempt: Vec::new(),
            lookup: Some(lookup),
            admit: Vec::new(),
        });
        let builder = crate::tls::reqwest_builder(crate::tls::Alpn::Http1).proxy(
            reqwest::Proxy::all(proxy.as_str())
                .expect("proxy url")
                .no_proxy(reqwest::NoProxy::from_string("cb-noproxy.test")),
        );
        let client = guard.guarded(builder, 10).build().expect("client");
        let error = client
            .get("http://start.test/")
            .send()
            .await
            .expect_err("the direct hop answers a private address: refused");
        server.abort();
        assert!(
            error_chain(&error).contains("denied"),
            "not a policy refusal: {}",
            error_chain(&error)
        );
        assert!(
            dial_lookups.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "the guard resolver did not vet the direct hop at dial"
        );
        assert_eq!(
            callback_lookups.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the redirect callback looked the NO_PROXY name up"
        );
    }

    /// MIK-11415 PROXY.2 (credential path).
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_credential_request_does_not_block_the_runtime_on_a_slow_lookup() {
        assert_credential_lookup_does_not_block("slow-cred.test").await;
    }

    #[tokio::test]
    async fn fetch_safe_returns_body() {
        let (base_url, server) = spawn_test_server(1, |request| {
            assert!(
                request.starts_with("GET /body HTTP/1.1\r\n"),
                "unexpected request: {request}"
            );
            TestResponse::ok(r#"{"hello":"world"}"#, "application/json")
        })
        .await;

        let client = AcceleratedClient::new().unwrap();
        let config = SafeFetchConfig::default();
        let resp = client
            .request_safe_with_validators(
                &format!("{base_url}/body"),
                SafeRequestOptions {
                    config,
                    ..SafeRequestOptions::default()
                },
                loopback_url_allowed_for_tests,
                loopback_redirect_allowed_for_tests,
            )
            .await
            .unwrap();
        let text = resp.text_lossy();
        assert!(
            text.contains("\"hello\":\"world\""),
            "Body should contain test server response content"
        );
        server.await.unwrap();
    }

    // ─── Body size cap ───────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_safe_caps_body_size() {
        let body = "x".repeat(256);
        let (base_url, server) = spawn_test_server(1, move |request| {
            assert!(
                request.starts_with("GET /large HTTP/1.1\r\n"),
                "unexpected request: {request}"
            );
            TestResponse::ok(body.clone().into_bytes(), "text/plain")
        })
        .await;

        let client = AcceleratedClient::new().unwrap();
        let config = SafeFetchConfig {
            max_body_size: 100, // Very small cap
            ..SafeFetchConfig::default()
        };
        let resp = client
            .request_safe_with_validators(
                &format!("{base_url}/large"),
                SafeRequestOptions {
                    config,
                    ..SafeRequestOptions::default()
                },
                loopback_url_allowed_for_tests,
                loopback_redirect_allowed_for_tests,
            )
            .await
            .unwrap();
        assert!(
            resp.body.len() <= 100,
            "Body should be capped at 100 bytes, got {}",
            resp.body.len()
        );
        server.await.unwrap();
    }

    // ─── accelerated_builder ─────────────────────────────────────────────

    // ─── MIK-11441 step 2: browser cookies judged at every hop ───────────

    use crate::auth::cookies::BrowserRows;

    /// Runs one chain that carries `rows`, the server answering by path.
    /// Returns, per request, its path and the cookie pairs it carried.
    async fn rows_chain(
        rows: &BrowserRows,
        start: &str,
        answer: impl Fn(&str, &str) -> TestResponse + Send + Sync + 'static,
        requests: usize,
    ) -> Vec<(String, Vec<String>)> {
        let seen = Arc::new(Mutex::new(Vec::<(String, Vec<String>)>::new()));
        let log = Arc::clone(&seen);
        let (base, server) = spawn_test_server(requests, move |request| {
            let path = request
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_owned();
            // Every host name of the chain is this one server: the port the
            // request came to is the one a redirect to "another host" names.
            let port = host_of(&request)
                .rsplit_once(':')
                .map(|(_, port)| port.to_owned())
                .unwrap_or_default();
            log.lock()
                .unwrap()
                .push((path.clone(), cookie_pairs_in_wire_order(&request)));
            answer(&path, &port)
        })
        .await;
        let addr = addr_of(&base);
        let client = chain_client(&[addr]);
        let pin = pin_all(addr);
        let mut dropped = Vec::new();
        client
            .request_safe_hops_with(
                &format!("http://jar.test:{}{start}", addr.port()),
                SafeRequestOptions::default(),
                pin.clone(),
                pin,
                HopRules {
                    gate: &NoGate,
                    read_body: ReadBody::Always,
                    lookup: None,
                    browser_rows: Some(rows),
                    carry: None,
                    transport: HopTransport::Browser,
                    tuning: HopTuning::default(),
                    own_jar: None,
                },
                &mut dropped,
            )
            .await
            .expect("the chain is followed");
        server.await.unwrap();
        seen.lock().unwrap().clone()
    }

    fn sid(value: &str) -> Vec<String> {
        vec![format!("sid={value}")]
    }

    /// The `name=value` pairs of the request's Cookie fields in the order they
    /// were sent, lower-cased (unlike [`cookie_pairs`], which sorts them).
    fn cookie_pairs_in_wire_order(request: &str) -> Vec<String> {
        request
            .lines()
            .filter_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("cookie:")
                    .map(str::to_owned)
            })
            .flat_map(|fields| {
                fields
                    .split(';')
                    .map(|pair| pair.trim().to_owned())
                    .filter(|pair| !pair.is_empty())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[tokio::test]
    async fn a_path_scoped_browser_cookie_is_not_sent_to_another_path_of_the_origin() {
        let rows = BrowserRows::for_test(&[("sid", "1", "jar.test", "/a", false)]);
        let seen = rows_chain(
            &rows,
            "/a/start",
            |path, _| match path {
                "/a/start" => TestResponse::redirect("/b/next"),
                _ => TestResponse::ok("done", "text/plain"),
            },
            2,
        )
        .await;
        assert_eq!(
            seen,
            [
                ("/a/start".to_owned(), sid("1")),
                ("/b/next".to_owned(), vec![])
            ]
        );
    }

    #[tokio::test]
    async fn a_browser_cookie_stays_on_its_own_path_and_stops_at_the_path_boundary() {
        let rows = BrowserRows::for_test(&[("sid", "1", "jar.test", "/a", false)]);
        let seen = rows_chain(
            &rows,
            "/a/start",
            |path, _| match path {
                "/a/start" => TestResponse::redirect("/a/deep"),
                "/a/deep" => TestResponse::redirect("/ab/next"),
                _ => TestResponse::ok("done", "text/plain"),
            },
            3,
        )
        .await;
        assert_eq!(
            seen,
            [
                ("/a/start".to_owned(), sid("1")),
                ("/a/deep".to_owned(), sid("1")),
                ("/ab/next".to_owned(), vec![]),
            ]
        );
    }

    #[tokio::test]
    async fn a_browser_cookie_does_not_come_back_after_the_chain_left_the_origin() {
        let rows = BrowserRows::for_test(&[("sid", "1", "jar.test", "/", false)]);
        let seen = rows_chain(
            &rows,
            "/a/start",
            |path, port| match path {
                "/a/start" => TestResponse::redirect(&format!("http://other.test:{port}/mid")),
                "/mid" => TestResponse::redirect(&format!("http://jar.test:{port}/a/back")),
                _ => TestResponse::ok("done", "text/plain"),
            },
            3,
        )
        .await;
        assert_eq!(
            seen,
            [
                ("/a/start".to_owned(), sid("1")),
                ("/mid".to_owned(), vec![]),
                ("/a/back".to_owned(), vec![]),
            ]
        );
    }

    /// Runs `starts` as successive chains of one visit that share a carry (the
    /// browser's `rows`, if any, belong to the origin of the first), one server
    /// answering by path. Returns, per request, its path and its cookie pairs.
    async fn carry_chains(
        rows: Option<BrowserRows>,
        starts: &[&str],
        answer: impl Fn(&str, &str) -> TestResponse + Send + Sync + 'static,
        requests: usize,
    ) -> Vec<(String, Vec<String>)> {
        let seen = Arc::new(Mutex::new(Vec::<(String, Vec<String>)>::new()));
        let log = Arc::clone(&seen);
        let (base, server) = spawn_test_server(requests, move |request| {
            let path = request
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_owned();
            let port = host_of(&request)
                .rsplit_once(':')
                .map(|(_, port)| port.to_owned())
                .unwrap_or_default();
            log.lock()
                .unwrap()
                .push((path.clone(), cookie_pairs_in_wire_order(&request)));
            answer(&path, &port)
        })
        .await;
        let addr = addr_of(&base);
        let client = chain_client(&[addr]);
        let pin = pin_all(addr);
        let carry = CookieCarry::default();
        {
            let mut state = carry.state();
            state.started = true;
            state.rows_origin = rows.is_some().then(|| {
                Url::parse(&format!("http://jar.test:{}/", addr.port()))
                    .unwrap()
                    .origin()
            });
            state.rows = rows;
        }
        for start in starts {
            let mut dropped = Vec::new();
            // A start that is a path is on `jar.test`; a full URL names `{port}`.
            let start_url = if start.starts_with('/') {
                format!("http://jar.test:{}{start}", addr.port())
            } else {
                start.replace("{port}", &addr.port().to_string())
            };
            client
                .request_safe_hops_with(
                    &start_url,
                    SafeRequestOptions::default(),
                    pin.clone(),
                    pin.clone(),
                    HopRules {
                        gate: &NoGate,
                        read_body: ReadBody::Always,
                        lookup: None,
                        browser_rows: None,
                        carry: Some(&carry),
                        transport: HopTransport::Browser,
                        tuning: HopTuning::default(),
                        own_jar: None,
                    },
                    &mut dropped,
                )
                .await
                .expect("the chain is followed");
        }
        server.await.unwrap();
        seen.lock().unwrap().clone()
    }

    fn ok_setting(cookies: &[&str]) -> TestResponse {
        let mut response = TestResponse::ok("done", "text/plain");
        for cookie in cookies {
            response
                .headers
                .push(("Set-Cookie".to_owned(), (*cookie).to_owned()));
        }
        response
    }

    /// A cookie the first request of a visit sets reaches the second by its
    /// own path, and not outside it.
    #[tokio::test]
    async fn a_cookie_the_first_chain_sets_is_sent_by_the_second_within_its_scope() {
        let seen = carry_chains(
            None,
            &["/form", "/post", "/other"],
            |path, _| match path {
                "/form" => ok_setting(&["csrf=t; Path=/post", "scoped=x; Path=/other/deep"]),
                _ => TestResponse::ok("done", "text/plain"),
            },
            3,
        )
        .await;
        assert_eq!(
            seen,
            [
                ("/form".to_owned(), vec![]),
                ("/post".to_owned(), vec!["csrf=t".to_owned()]),
                ("/other".to_owned(), vec![]),
            ]
        );
    }

    /// A name the first chain's server cleared is not resent from the browser's
    /// rows by the second.
    #[tokio::test]
    async fn a_name_the_first_chain_cleared_is_not_resent_from_the_browser_rows() {
        let rows = BrowserRows::for_test(&[("sid", "1", "jar.test", "/", false)]);
        let seen = carry_chains(
            Some(rows),
            &["/form", "/post"],
            |path, _| match path {
                "/form" => ok_setting(&["sid=; Max-Age=0; Path=/"]),
                _ => TestResponse::ok("done", "text/plain"),
            },
            2,
        )
        .await;
        assert_eq!(
            seen,
            [("/form".to_owned(), sid("1")), ("/post".to_owned(), vec![]),]
        );
    }

    /// The browser's cookies reach the second chain while the first stayed on
    /// the origin, and never when the first left it, even if it came back.
    #[tokio::test]
    async fn browser_rows_do_not_return_to_a_second_chain_after_the_first_left_the_origin() {
        let rows = BrowserRows::for_test(&[("sid", "1", "jar.test", "/", false)]);
        let stayed = carry_chains(
            Some(rows.clone()),
            &["/form", "/post"],
            |_, _| TestResponse::ok("done", "text/plain"),
            2,
        )
        .await;
        assert_eq!(stayed[1], ("/post".to_owned(), sid("1")));

        let left = carry_chains(
            Some(rows),
            &["/form", "/post"],
            |path, port| match path {
                "/form" => TestResponse::redirect(&format!("http://other.test:{port}/mid")),
                "/mid" => TestResponse::redirect(&format!("http://jar.test:{port}/back")),
                _ => TestResponse::ok("done", "text/plain"),
            },
            4,
        )
        .await;
        assert_eq!(
            left,
            [
                ("/form".to_owned(), sid("1")),
                ("/mid".to_owned(), vec![]),
                ("/back".to_owned(), vec![]),
                ("/post".to_owned(), vec![]),
            ]
        );
    }

    /// A cookie with a shared `Domain` that one host set goes to that host's
    /// next request, and not to a sibling host.
    #[tokio::test]
    async fn a_cookie_with_a_shared_domain_does_not_reach_a_sibling_host_through_a_carry() {
        let answer = |path: &str, _: &str| match path {
            "/form" => ok_setting(&["page=p; Domain=example.test; Path=/"]),
            _ => TestResponse::ok("done", "text/plain"),
        };
        let same = carry_chains(
            None,
            &[
                "http://a.example.test:{port}/form",
                "http://a.example.test:{port}/post",
            ],
            answer,
            2,
        )
        .await;
        assert_eq!(same[1], ("/post".to_owned(), vec!["page=p".to_owned()]));
        let sibling = carry_chains(
            None,
            &[
                "http://a.example.test:{port}/form",
                "http://b.example.test:{port}/post",
            ],
            answer,
            2,
        )
        .await;
        assert_eq!(sibling[1], ("/post".to_owned(), vec![]));
    }

    #[tokio::test]
    async fn a_server_that_clears_the_cookie_keeps_it_cleared_for_the_rest_of_the_chain() {
        let rows = BrowserRows::for_test(&[("sid", "1", "jar.test", "/", false)]);
        let seen = rows_chain(
            &rows,
            "/a/start",
            |path, _| match path {
                "/a/start" => {
                    TestResponse::redirect_setting_cookie("/a/next", "sid=; Max-Age=0; Path=/")
                }
                _ => TestResponse::ok("done", "text/plain"),
            },
            2,
        )
        .await;
        assert_eq!(
            seen,
            [
                ("/a/start".to_owned(), sid("1")),
                ("/a/next".to_owned(), vec![])
            ]
        );
    }

    #[tokio::test]
    async fn a_server_update_of_the_cookie_wins_over_the_browser_value() {
        let rows = BrowserRows::for_test(&[("sid", "1", "jar.test", "/", false)]);
        let seen = rows_chain(
            &rows,
            "/a/start",
            |path, _| match path {
                "/a/start" => TestResponse::redirect_setting_cookie("/a/next", "sid=2; Path=/"),
                _ => TestResponse::ok("done", "text/plain"),
            },
            2,
        )
        .await;
        assert_eq!(
            seen,
            [
                ("/a/start".to_owned(), sid("1")),
                ("/a/next".to_owned(), sid("2"))
            ]
        );
    }

    #[tokio::test]
    async fn a_rejected_set_cookie_still_drops_the_browser_cookie_of_that_name() {
        let rows = BrowserRows::for_test(&[("sid", "1", "jar.test", "/", false)]);
        let seen = rows_chain(
            &rows,
            "/a/start",
            |path, _| match path {
                "/a/start" => TestResponse::redirect_setting_cookie(
                    "/a/next",
                    "sid=evil; Domain=other.example; Path=/",
                ),
                _ => TestResponse::ok("done", "text/plain"),
            },
            2,
        )
        .await;
        assert_eq!(
            seen,
            [
                ("/a/start".to_owned(), sid("1")),
                ("/a/next".to_owned(), vec![])
            ]
        );
    }

    /// The stated limit of retiring by name: a server's cookie of the name at
    /// one path also ends the browser cookie of that name at every other path.
    /// Coarser than a browser; it sends fewer cookies, never more.
    #[tokio::test]
    async fn a_server_cookie_of_a_name_at_one_path_ends_the_browser_cookie_of_that_name_everywhere()
    {
        let rows = BrowserRows::for_test(&[("n", "1", "jar.test", "/a", false)]);
        let seen = rows_chain(
            &rows,
            "/a/start",
            |path, _| match path {
                "/a/start" => TestResponse::redirect_setting_cookie("/a/next", "n=2; Path=/x"),
                _ => TestResponse::ok("done", "text/plain"),
            },
            2,
        )
        .await;
        assert_eq!(
            seen,
            [
                ("/a/start".to_owned(), vec!["n=1".to_owned()]),
                ("/a/next".to_owned(), vec![])
            ]
        );
    }

    /// A Set-Cookie field whose value holds non-ASCII bytes still names its cookie.
    #[test]
    fn a_set_cookie_name_is_read_even_when_later_bytes_are_not_ascii() {
        let mut headers = HeaderMap::new();
        headers.append(
            reqwest::header::SET_COOKIE,
            reqwest::header::HeaderValue::from_bytes(b"sid=caf\xe9; Path=/").unwrap(),
        );
        headers.append(
            reqwest::header::SET_COOKIE,
            reqwest::header::HeaderValue::from_static("other=1; Path=/"),
        );
        headers.append(
            reqwest::header::SET_COOKIE,
            reqwest::header::HeaderValue::from_static("no-equals-sign"),
        );
        let names: Vec<String> = set_cookie_names(&headers).collect();
        assert_eq!(names, ["sid", "other"]);
    }

    #[tokio::test]
    async fn two_browser_cookies_of_one_name_at_different_paths_both_go_longest_path_first() {
        let rows = BrowserRows::for_test(&[
            ("n", "aaa", "jar.test", "/", false),
            ("n", "zzz", "jar.test", "/a", false),
        ]);
        let seen = rows_chain(
            &rows,
            "/a/start",
            |_, _| TestResponse::ok("done", "text/plain"),
            1,
        )
        .await;
        assert_eq!(
            seen,
            [(
                "/a/start".to_owned(),
                vec!["n=zzz".to_owned(), "n=aaa".to_owned()]
            )]
        );
    }

    #[tokio::test]
    async fn a_secure_browser_cookie_is_not_sent_over_plain_http_in_a_chain() {
        let rows = BrowserRows::for_test(&[("sid", "1", "jar.test", "/", true)]);
        let seen = rows_chain(
            &rows,
            "/a/start",
            |path, _| match path {
                "/a/start" => TestResponse::redirect("/a/next"),
                _ => TestResponse::ok("done", "text/plain"),
            },
            2,
        )
        .await;
        assert_eq!(
            seen,
            [
                ("/a/start".to_owned(), vec![]),
                ("/a/next".to_owned(), vec![])
            ]
        );
    }

    /// MIK-11441 SCOPE.5: the cookie selector gives a Secure cookie to an https
    /// URL and not to an http URL of the same host. This checks the selection
    /// for two URLs only; the per-hop use of it in a redirect chain, and the
    /// drop on a change of origin, are covered by the chain tests above. (The
    /// bench server cannot speak TLS, so there is no wire test of an
    /// https-to-http hop.)
    #[test]
    fn a_secure_cookie_goes_with_an_https_hop_and_not_with_a_later_http_hop_to_the_same_host() {
        let rows = BrowserRows::for_test(&[("sid", "1", "jar.test", "/", true)]);
        let touched = std::collections::HashSet::new();
        let https = Url::parse("https://jar.test/a").unwrap();
        let http = Url::parse("http://jar.test/b").unwrap();
        assert_eq!(rows.header_for(&https, &touched), "sid=1");
        assert_eq!(rows.header_for(&http, &touched), "");
    }

    // ─── accelerated_builder (continued) ─────────────────────────────────

    #[test]
    fn accelerated_builder_builds_with_h2_adaptive() {
        let headers = reqwest::header::HeaderMap::new();
        let client = accelerated_builder(&headers, TransportMode::Http2Adaptive)
            .redirect(reqwest::redirect::Policy::limited(5))
            .build();
        assert!(client.is_ok());
    }
}
