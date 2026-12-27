// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! TLS fingerprint impersonation for anti-bot bypass.
//!
//! Uses `rquest` (reqwest fork with `BoringSSL`) to produce Chrome/Safari/Firefox
//! TLS fingerprints that pass edge-level JA3/JA4 checks. This is the only
//! reliable way to fetch content from sites like `LinkedIn` that reject non-browser
//! TLS handshakes with HTTP 999.
//!
//! Key design: do NOT mix nab's `BrowserProfile` headers with rquest's emulation.
//! rquest sets User-Agent, Sec-CH-UA, and other headers automatically to match
//! the emulated TLS fingerprint. Overriding them would create a detectable mismatch.

use anyhow::{Context, Result, bail};
use rquest::StatusCode;
use rquest_util::{Emulation, Profile};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// Registrable domains that require TLS fingerprint impersonation. A host
/// matches when it equals one of these or is a subdomain of one.
///
/// These sites check TLS fingerprints at the CDN edge and reject requests
/// from non-browser TLS stacks (rustls, etc.) with bot-detection responses.
const IMPERSONATION_DOMAINS: &[&str] = &[
    "linkedin.com",
    // Future: instagram.com, facebook.com
];

/// Redirect hops followed inside the impersonation domains.
const MAX_REDIRECTS: usize = 10;

fn is_impersonation_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    IMPERSONATION_DOMAINS.iter().any(|domain| {
        host == *domain
            || host
                .strip_suffix(domain)
                .is_some_and(|rest| rest.ends_with('.'))
    })
}

/// Check whether a URL targets a domain that requires TLS impersonation.
///
/// Matches the parsed host, never a substring of the URL, and only over
/// https: the impersonation client attaches session cookies.
pub fn needs_impersonation(url: &str) -> bool {
    url::Url::parse(url)
        .ok()
        .filter(|u| u.scheme() == "https")
        .and_then(|u| u.host_str().map(is_impersonation_host))
        .unwrap_or(false)
}

/// Select the browser emulation profile for the given URL.
///
/// Chrome 137 is chosen as the default: a recent, widely-deployed Chrome
/// `Profile` in `wreq-util` = high probability of matching `LinkedIn`'s browser
/// whitelist. Older profiles (e.g. Chrome 136) get rejected with HTTP 999.
fn select_emulation(_url: &str) -> Profile {
    Profile::Chrome137
}

/// Response from an impersonated fetch.
pub struct ImpersonatedResponse {
    pub status: StatusCode,
    pub content_type: String,
    pub body: String,
}

/// HTTP method for impersonated requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImpersonatedMethod {
    Get,
    Post,
}

/// Fetch a URL using TLS fingerprint impersonation.
///
/// Builds a fresh `rquest` client with Chrome 137 TLS fingerprint.
/// The client sets its own User-Agent and Sec-CH-UA headers matching
/// the TLS profile — do NOT override these.
///
/// `cookies` is the browser cookie header value (e.g., `"li_at=AQ...; JSESSIONID=..."`)
pub async fn fetch_impersonated(
    url: &str,
    cookies: Option<&str>,
    extra_headers: Option<&[(String, String)]>,
) -> Result<ImpersonatedResponse> {
    request_impersonated(ImpersonatedMethod::Get, url, cookies, extra_headers, None).await
}

/// The request for `url`, with the top-level-navigation hints wreq's emulation
/// does not set:
///   - Upgrade-Insecure-Requests: every Chrome top-level nav
///   - Sec-Fetch-User: ?1                — user-initiated nav
///   - Cache-Control / Pragma           — cold-load nav (typed URL)
///
/// `body` is only used for POST.
fn navigation_request(
    client: &rquest::Client,
    method: ImpersonatedMethod,
    url: &str,
    body: Option<Vec<u8>>,
) -> rquest::RequestBuilder {
    match method {
        ImpersonatedMethod::Get => client
            .get(url)
            .header("upgrade-insecure-requests", "1")
            .header("sec-fetch-user", "?1")
            .header("cache-control", "max-age=0"),
        ImpersonatedMethod::Post => {
            let mut req = client
                .post(url)
                .header("upgrade-insecure-requests", "1")
                .header("sec-fetch-user", "?1")
                .header("cache-control", "no-cache");
            if let Some(payload) = body {
                req = req.body(payload);
            }
            req
        }
    }
}

/// Send a request using TLS fingerprint impersonation. GET or POST.
///
/// `body` is only used for POST. Pass `None` for GET. Caller is responsible
/// for setting `content-type` in `extra_headers` when sending POST bodies.
pub async fn request_impersonated(
    method: ImpersonatedMethod,
    url: &str,
    cookies: Option<&str>,
    extra_headers: Option<&[(String, String)]>,
    body: Option<Vec<u8>>,
) -> Result<ImpersonatedResponse> {
    if !needs_impersonation(url) {
        bail!("TLS impersonation is limited to {IMPERSONATION_DOMAINS:?}; refusing {url}");
    }
    let profile = select_emulation(url);

    let emulation_option = Emulation::builder().profile(profile).build();

    // BoringSSL has no distrust list and wreq exposes no verify hook, so the
    // root store is the control: the bundle minus every root that issued or
    // cross-signed the compromised eMudhra intermediates.
    let roots = crate::tls::impersonate_roots();
    let cert_store = rquest::tls::trust::CertStore::from_der_certs(&roots)
        .context("Failed to build impersonation root store")?;

    // Redirects are followed only inside the impersonation domains and only
    // over https. An off-domain hop is recorded and stopped here, then fetched
    // below by the standard client.
    let stopped: Arc<Mutex<Option<StoppedHop>>> = Arc::default();
    let record = Arc::clone(&stopped);
    let effective = Mutex::new(method);
    let redirect = rquest::redirect::Policy::custom(move |attempt| {
        let hops = attempt.previous.len();
        let mut current = effective.lock().unwrap_or_else(PoisonError::into_inner);
        match hop_action(hops, attempt.uri.scheme_str(), attempt.uri.host()) {
            action @ (HopAction::TooManyHops | HopAction::NotHttps) => {
                attempt.error(action.refusal().unwrap_or("redirect refused"))
            }
            HopAction::Follow => {
                *current = method_after(*current, attempt.status);
                attempt.follow()
            }
            HopAction::Stop => {
                *record.lock().unwrap_or_else(PoisonError::into_inner) = Some(StoppedHop {
                    target: attempt.uri.to_string(),
                    status: attempt.status,
                    hops,
                    method: *current,
                });
                attempt.stop()
            }
        }
    });

    let client = impersonating_builder(Arc::default())
        .emulation(emulation_option)
        .tls_cert_store(cert_store)
        .redirect(redirect)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .context("Failed to build impersonating HTTP client")?;

    // IMPORTANT: do NOT override Accept / Accept-Language / sec-ch-ua / User-Agent.
    // wreq's Chrome emulation already sets the canonical Chrome 137 versions of
    // these. Overriding them here creates a header/TLS-fingerprint mismatch that
    // LinkedIn (and others) reject with HTTP 999.
    let mut request = navigation_request(&client, method, url, body);

    if let Some(cookie_val) = cookies {
        request = request.header("Cookie", cookie_val);
    }

    if let Some(headers) = extra_headers {
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
    }

    let response = request
        .send()
        .await
        .context("Impersonated request failed")?;

    let stopped = stopped
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some(hop) = stopped {
        return fetch_off_domain(&hop).await;
    }

    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("text/html")
        .to_string();

    let body = read_text_capped_wreq(response, crate::ssrf::DEFAULT_MAX_BODY_SIZE).await?;

    Ok(ImpersonatedResponse {
        status,
        content_type,
        body,
    })
}

/// A body read error without the request URI it may carry (a form's fields or
/// a token can sit in it).
fn read_failure(error: rquest::Error) -> anyhow::Error {
    anyhow::Error::new(error.without_uri()).context("Failed to read impersonated response body")
}

/// Append one body frame to `buf`, refusing a frame that would take the total
/// past `cap`. The frame is judged whole before it is copied, so a refused frame
/// leaves `buf` as it was (MIK-11469).
fn push_frame(buf: &mut Vec<u8>, frame: &[u8], cap: usize) -> Result<()> {
    if frame.len() > cap.saturating_sub(buf.len()) {
        return Err(crate::http_client::BodyTooLarge { cap }.into());
    }
    buf.extend_from_slice(frame);
    Ok(())
}

/// The body of `response` as text, under the size cap. It counts the data
/// frames AFTER wreq has undone gzip, brotli, zstd or deflate (a small wire
/// body can inflate far past the cap), ignores Content-Length, skips trailers,
/// and refuses the first frame that would take the kept bytes past the cap
/// instead of waiting for the end. The cap bounds what is KEPT; peak memory is
/// that plus the one frame in hand and the buffer's own growth. The
/// text is decoded by the page rule, as the other readers do. A read error
/// has its request URI removed: it may hold a form's fields or a token.
async fn read_text_capped_wreq(response: rquest::Response, cap: usize) -> Result<String> {
    use http_body_util::BodyExt;

    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let mut body = std::pin::pin!(response);
    let mut bytes = Vec::with_capacity(cap.min(1 << 20));
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(read_failure)?;
        if let Some(data) = frame.data_ref() {
            push_frame(&mut bytes, data, cap)?;
        }
    }
    Ok(crate::content::charset::decode_body(&bytes, &content_type).into_owned())
}

/// What the impersonation client does with one redirect hop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HopAction {
    /// Follow it on the impersonation client, with its cookies.
    Follow,
    /// Stop here; the hand-off fetches it with no credentials.
    Stop,
    /// Refuse: the redirect cap is used up.
    TooManyHops,
    /// Refuse: the target is not https.
    NotHttps,
}

impl HopAction {
    /// The error text of a refused hop; `None` for a hop that is not refused.
    fn refusal(self) -> Option<&'static str> {
        match self {
            Self::TooManyHops => Some("too many redirects"),
            Self::NotHttps => Some("refusing a plaintext redirect from the impersonation client"),
            Self::Follow | Self::Stop => None,
        }
    }
}

/// The decision for one hop: `hops` already followed, the target's scheme
/// and host. Pure, so the redirect rules are testable without a TLS server.
/// The cap is checked before the scheme, as the policy always did.
fn hop_action(hops: usize, scheme: Option<&str>, host: Option<&str>) -> HopAction {
    if hops >= MAX_REDIRECTS {
        HopAction::TooManyHops
    } else if scheme != Some("https") {
        HopAction::NotHttps
    } else if host.is_some_and(is_impersonation_host) {
        HopAction::Follow
    } else {
        HopAction::Stop
    }
}

/// The headers of the hand-off request: only what a browser navigation sends
/// for the page itself. Never a cookie nor any credential header.
fn handoff_headers() -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static(HANDOFF_ACCEPT),
    );
    headers
}

/// An off-domain redirect the impersonation policy stopped at.
#[derive(Debug)]
struct StoppedHop {
    target: String,
    status: StatusCode,
    /// Redirect hops already used before this one.
    hops: usize,
    /// The method in effect when this redirect arrived (an earlier in-domain
    /// 301/302/303 may already have turned a POST into a GET).
    method: ImpersonatedMethod,
}

/// Browser-style navigation preference for the handed-off request (the
/// standard client otherwise prefers Markdown).
const HANDOFF_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";

/// Checks that an off-domain redirect may be followed as a cookie-free GET.
///
/// 301/302/303 turn into GET, as browsers do. A 307/308 must repeat the
/// method and body; replaying a `LinkedIn` POST body to another origin is
/// refused instead.
fn handoff_allowed(method: ImpersonatedMethod, status: StatusCode) -> Result<()> {
    match (method, status.as_u16()) {
        (_, 301..=303) | (ImpersonatedMethod::Get, 307 | 308) => Ok(()),
        (ImpersonatedMethod::Post, 307 | 308) => {
            bail!("refusing to replay a POST across origins on a {status} redirect")
        }
        _ => bail!("unexpected redirect status {status}"),
    }
}

/// The standard client truncates at its cap; the hand-off fetches one byte
/// more, so a body past the cap is an error rather than silent truncation.
fn within_body_cap(len: usize, target: &str) -> Result<()> {
    let cap = crate::ssrf::DEFAULT_MAX_BODY_SIZE;
    if len > cap {
        // Scheme, host and port only: a signed redirect URL stays out of the text.
        let origin = url::Url::parse(target)
            .ok()
            .map(|url| url.origin())
            .filter(url::Origin::is_tuple)
            .map_or_else(
                || "the redirect target".to_owned(),
                |origin| origin.ascii_serialization(),
            );
        bail!("redirect target {origin} exceeded the {cap}-byte body cap");
    }
    Ok(())
}

/// Redirect hops left for the hand-off, counted against the original request.
/// Zero still lets the hand-off fetch the destination; only a further
/// redirect is then refused.
fn remaining_redirects(hops_used: usize) -> u32 {
    let left = MAX_REDIRECTS.saturating_sub(hops_used + 1);
    u32::try_from(left).unwrap_or(u32::MAX)
}

/// The method a client uses after following `status`: 301/302 turn a POST
/// into a GET (as browsers do), 303 always does, 307/308 keep it.
fn method_after(method: ImpersonatedMethod, status: StatusCode) -> ImpersonatedMethod {
    match status.as_u16() {
        301..=303 => ImpersonatedMethod::Get,
        _ => method,
    }
}

/// Follow an off-domain hop with the standard client: nab's enforced TLS
/// verifier, SSRF checks, and no cookies or extra headers (they belong to the
/// impersonation domain and must not cross origins).
async fn fetch_off_domain(hop: &StoppedHop) -> Result<ImpersonatedResponse> {
    use crate::http_client::{SafeFetchConfig, SafeRequestOptions};
    use crate::ssrf::DEFAULT_MAX_BODY_SIZE;

    handoff_allowed(hop.method, hop.status)?;
    let options = SafeRequestOptions {
        method: reqwest::Method::GET,
        headers: handoff_headers(),
        config: SafeFetchConfig {
            max_redirects: remaining_redirects(hop.hops),
            // One byte over the cap reveals truncation, which becomes an error.
            max_body_size: DEFAULT_MAX_BODY_SIZE + 1,
            prefer_markdown: false,
        },
        ..SafeRequestOptions::default()
    };
    let client = crate::http_client::AcceleratedClient::new_guarded(
        crate::ssrf::SsrfPolicy::deny_all(),
        crate::http_client::Redirects::Follow,
        &crate::http_client::Route::Environment,
    )?;
    let response = client.request_safe(&hop.target, options).await?;
    within_body_cap(response.body.len(), &hop.target)?;
    Ok(ImpersonatedResponse {
        status: response.status,
        content_type: response.content_type,
        body: String::from_utf8_lossy(&response.body).into_owned(),
    })
}

#[cfg(test)]
mod body_tests;

#[cfg(test)]
mod suffix_tests;

/// The cookie provider the impersonating client writes through: a `Set-Cookie`
/// whose `Domain` is a public suffix is dropped before the jar sees it
/// (MIK-11536 row 2; wreq's jar keeps no suffix list).
struct SuffixGuardedJar(Arc<rquest::cookie::Jar>);

/// The impersonating client's builder before emulation, trust and timeouts:
/// its cookies go through the suffix guard into `jar`. Production and the
/// suffix test both build from it, so dropping the guard fails the test.
#[allow(
    clippy::disallowed_methods,
    reason = "the one impersonation client; trust is pinned by tls_cert_store"
)]
fn impersonating_builder(jar: Arc<rquest::cookie::Jar>) -> rquest::ClientBuilder {
    rquest::Client::builder().cookie_provider(Arc::new(SuffixGuardedJar(jar)))
}

impl rquest::cookie::CookieStore for SuffixGuardedJar {
    fn set_cookies(
        &self,
        cookie_headers: &mut dyn Iterator<Item = &rquest::header::HeaderValue>,
        uri: &rquest::Uri,
    ) {
        let kept: Vec<&rquest::header::HeaderValue> = cookie_headers
            .filter(|header| !crate::session::bytes_set_suffix_domain(header.as_bytes()))
            .collect();
        rquest::cookie::CookieStore::set_cookies(&*self.0, &mut kept.into_iter(), uri);
    }

    fn cookies(&self, uri: &rquest::Uri, version: rquest::Version) -> rquest::cookie::Cookies {
        rquest::cookie::CookieStore::cookies(&*self.0, uri, version)
    }
}

#[cfg(test)]
mod stealth_tests;

/// The host guard of the `--stealth` route: the operator's own list, never the
/// built-in domains. `allowed` holds lower-case host names; a host matches an
/// entry when it equals it or is a subdomain of it.
fn host_listed(allowed: &[String], host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    !host.is_empty()
        && allowed.iter().any(|entry| {
            let entry = entry.trim_end_matches('.').to_ascii_lowercase();
            // An entry with no dot (`com`, `test`) is a typo or a bare suffix: it
            // lists nothing, so a slip cannot list a whole suffix.
            entry.contains('.')
                && (host == entry
                    || host
                        .strip_suffix(entry.as_str())
                        .is_some_and(|rest| rest.ends_with('.')))
        })
}

/// Why `url` may not be fetched on the `--stealth` route, if it may not:
/// not https, user info, or a host the list does not hold. Pure, so it is
/// tested without a network. Messages name no secret.
fn stealth_refusal(allowed: &[String], url: &str) -> Option<String> {
    let refuse = |why: &str| Some(format!("--stealth: refused, {why}"));
    let Ok(parsed) = url::Url::parse(url) else {
        return refuse("the URL is not a URL");
    };
    if parsed.scheme() != "https" {
        return refuse("the URL is not https (this route sends only over https)");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return refuse("the URL has user info");
    }
    let Some(host) = parsed.host_str() else {
        return refuse("the URL has no host");
    };
    if !host_listed(allowed, host) {
        return refuse(&format!("{host} is not on NAB_STEALTH_ALLOWLIST"));
    }
    None
}

/// The text of a redirect the `--stealth` route does not follow: the status
/// and the target's scheme, host and port, never its path, query or user info.
fn stealth_redirect_text(status: StatusCode, target: &str) -> String {
    let origin = url::Url::parse(target)
        .ok()
        .map(|url| url.origin())
        .filter(url::Origin::is_tuple)
        .map(|origin| origin.ascii_serialization());
    match origin {
        Some(origin) => format!(
            "--stealth: refused, the site answered {status} and sends the request to the origin \
             {origin}; this route follows no redirect: run it again with that address if it is \
             on NAB_STEALTH_ALLOWLIST"
        ),
        None => format!(
            "--stealth: refused, the site answered {status} with no usable address to go to; \
             this route follows no redirect"
        ),
    }
}

/// The `--stealth` route (MIK-6365): one GET through the impersonating client
/// for a host on the operator's list, no redirect followed. A redirect is the
/// answer: the error names its status and the target's scheme and host.
///
/// Hidden: it exists for the `nab` command line, which reads the list from
/// `NAB_STEALTH_ALLOWLIST`; every other caller keeps [`request_impersonated`]
/// and its built-in domains. `pinned` is required: the address the caller's own
/// address policy approved for this host, to which the connection goes (the
/// certificate is still checked for the host name); the route never looks the
/// name up itself.
#[doc(hidden)]
pub async fn request_impersonated_for(
    allowed: &[String],
    url: &str,
    cookies: Option<&str>,
    pinned: std::net::SocketAddr,
) -> Result<ImpersonatedResponse> {
    if let Some(reason) = stealth_refusal(allowed, url) {
        bail!("{reason}");
    }
    let roots = crate::tls::impersonate_roots();
    let store = rquest::tls::trust::CertStore::from_der_certs(&roots)
        .context("Failed to build impersonation root store")?;
    stealth_get(store, url, cookies, Some(pinned)).await
}

/// The send of the `--stealth` route with the trust store as a parameter, so a
/// test can reach a local TLS origin through the very code the route runs. It
/// does not check the host: [`request_impersonated_for`] does, first. With
/// `pinned`, the connection goes to that address (the one the caller's address
/// policy approved) while the certificate is still checked for the host name.
async fn stealth_get(
    store: rquest::tls::trust::CertStore,
    url: &str,
    cookies: Option<&str>,
    pinned: Option<std::net::SocketAddr>,
) -> Result<ImpersonatedResponse> {
    #[allow(
        clippy::disallowed_methods,
        reason = "the one impersonation client; trust is pinned by tls_cert_store"
    )]
    let mut builder = rquest::Client::builder()
        .emulation(Emulation::builder().profile(select_emulation(url)).build())
        .tls_cert_store(store)
        // No proxy and no redirect on this route: a 3xx is the answer.
        .no_proxy()
        .redirect(rquest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30));
    // One canonical URL for the pin and the request, so the connection goes to
    // the address approved for the very host the request names.
    let parsed = url::Url::parse(url).context("the URL is not a URL")?;
    if let Some(address) = pinned {
        let Some(host) = parsed.host_str() else {
            bail!("no host to pin the approved address to");
        };
        builder = builder.resolve(host.to_owned(), address);
    }
    let client = builder
        .build()
        .context("Failed to build impersonating HTTP client")?;
    let mut request = navigation_request(&client, ImpersonatedMethod::Get, parsed.as_str(), None);
    if let Some(cookie_val) = cookies {
        request = request.header("Cookie", cookie_val);
    }
    let response = request
        .send()
        .await
        .map_err(|error| anyhow::Error::new(error.without_uri()))
        .context("Impersonated request failed")?;
    let status = response.status();
    if status.is_redirection() {
        let target = response
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .and_then(|location| url::Url::parse(url).ok()?.join(location).ok())
            .map(String::from)
            .unwrap_or_default();
        bail!("{}", stealth_redirect_text(status, &target));
    }
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("text/html")
        .to_string();
    let body = read_text_capped_wreq(response, crate::ssrf::DEFAULT_MAX_BODY_SIZE).await?;
    Ok(ImpersonatedResponse {
        status,
        content_type,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_linkedin_domains() {
        assert!(needs_impersonation("https://www.linkedin.com/in/someuser"));
        assert!(needs_impersonation(
            "https://linkedin.com/company/somecompany"
        ));
        assert!(needs_impersonation(
            "https://www.linkedin.com/posts/user_topic-123"
        ));
    }

    #[test]
    fn ignores_non_impersonation_domains() {
        assert!(!needs_impersonation("https://example.com"));
        assert!(!needs_impersonation("https://twitter.com/user/status/123"));
        assert!(!needs_impersonation("https://github.com/user/repo"));
    }

    // MIK-11450.UPB.2 (PR 544): what the off-domain hand-off sends is the
    // navigation Accept and nothing else, so no caller header, cookie or
    // credential crosses to another origin. Fails when `handoff_headers` gains
    // a header (one-line revert: insert a COOKIE or AUTHORIZATION value there).
    #[test]
    fn the_off_domain_hand_off_carries_only_the_navigation_accept() {
        let headers = handoff_headers();
        assert_eq!(headers.len(), 1, "{headers:?}");
        assert_eq!(headers[reqwest::header::ACCEPT], HANDOFF_ACCEPT);
        assert!(!headers.contains_key(reqwest::header::COOKIE));
        assert!(!headers.contains_key(reqwest::header::AUTHORIZATION));
    }

    #[test]
    fn matches_the_parsed_host_not_a_substring() {
        assert!(!needs_impersonation(
            "https://evil.example/?next=linkedin.com"
        ));
        assert!(!needs_impersonation("https://linkedin.com.evil.example/"));
        assert!(!needs_impersonation("https://notlinkedin.com/"));
        assert!(!needs_impersonation(
            "https://evil.example/linkedin.com/in/x"
        ));
        assert!(!needs_impersonation("not a url linkedin.com"));
        assert!(needs_impersonation("https://LinkedIn.com./in/x"));
        assert!(needs_impersonation("https://de.linkedin.com/in/x"));
    }

    #[test]
    fn requires_https_before_attaching_cookies() {
        assert!(!needs_impersonation("http://www.linkedin.com/in/x"));
        assert!(!needs_impersonation("ws://www.linkedin.com/"));
    }

    #[tokio::test]
    async fn refuses_plaintext_linkedin_urls() {
        let err = request_impersonated(
            ImpersonatedMethod::Get,
            "http://www.linkedin.com/in/x",
            Some("li_at=secret"),
            None,
            None,
        )
        .await
        .err()
        .expect("must refuse");
        assert!(err.to_string().contains("limited to"), "{err}");
    }

    #[test]
    fn handoff_turns_moved_and_see_other_into_get() {
        for status in [301, 302, 303] {
            let status = StatusCode::from_u16(status).unwrap();
            assert!(handoff_allowed(ImpersonatedMethod::Get, status).is_ok());
            assert!(handoff_allowed(ImpersonatedMethod::Post, status).is_ok());
        }
    }

    #[test]
    fn handoff_refuses_to_replay_a_post_across_origins() {
        for status in [307, 308] {
            let status = StatusCode::from_u16(status).unwrap();
            assert!(handoff_allowed(ImpersonatedMethod::Get, status).is_ok());
            let err = handoff_allowed(ImpersonatedMethod::Post, status).unwrap_err();
            assert!(err.to_string().contains("replay a POST"), "{err}");
        }
    }

    #[test]
    fn handoff_only_follows_redirect_statuses() {
        for status in [200, 304, 404] {
            let status = StatusCode::from_u16(status).unwrap();
            assert!(handoff_allowed(ImpersonatedMethod::Get, status).is_err());
        }
    }

    #[test]
    fn handoff_spends_the_original_redirect_budget() {
        assert_eq!(remaining_redirects(0), 9);
        assert_eq!(remaining_redirects(8), 1);
        // The policy allows the hop at 9 used; the hand-off may fetch the
        // destination but follow no further redirect.
        assert_eq!(remaining_redirects(9), 0);
        assert_eq!(remaining_redirects(MAX_REDIRECTS), 0);
    }

    #[test]
    fn an_in_domain_see_other_turns_the_post_into_a_get() {
        use ImpersonatedMethod::{Get, Post};
        let status = |code| StatusCode::from_u16(code).unwrap();
        assert_eq!(method_after(Post, status(302)), Get);
        assert_eq!(method_after(Post, status(303)), Get);
        assert_eq!(method_after(Post, status(307)), Post);
        assert_eq!(method_after(Get, status(308)), Get);
        // POST, in-domain 302 → GET, then off-domain 307: allowed as GET.
        let effective = method_after(Post, status(302));
        assert!(handoff_allowed(effective, status(307)).is_ok());
    }

    #[test]
    fn handoff_body_over_the_cap_is_an_error() {
        let cap = crate::ssrf::DEFAULT_MAX_BODY_SIZE;
        assert!(within_body_cap(cap, "https://x.example/").is_ok());
        let err = within_body_cap(cap + 1, "https://x.example/").unwrap_err();
        assert!(err.to_string().contains("body cap"), "{err}");
    }

    #[test]
    fn handoff_prefers_html_like_a_browser_navigation() {
        assert!(HANDOFF_ACCEPT.starts_with("text/html"));
        assert!(!HANDOFF_ACCEPT.contains("markdown"));
    }

    /// MIK-9897.AC3: the request that follows a redirect off the impersonation
    /// domains carries no cookie and no credential header.
    #[test]
    fn the_handoff_request_carries_no_credentials() {
        use reqwest::header::{ACCEPT, AUTHORIZATION, COOKIE, PROXY_AUTHORIZATION};
        let headers = handoff_headers();
        assert_eq!(headers.get(ACCEPT).unwrap(), HANDOFF_ACCEPT);
        for name in [COOKIE, AUTHORIZATION, PROXY_AUTHORIZATION] {
            assert!(
                !headers.contains_key(&name),
                "{name} must not cross origins"
            );
        }
        assert_eq!(headers.len(), 1, "only Accept: {headers:?}");
    }

    /// The redirect table of `redirect_hops_follow_curls_rules`, kept out of
    /// the test body.
    mod curl_rows {
        use super::*;
        use HopAction::{Follow, NotHttps, Stop, TooManyHops};
        use ImpersonatedMethod::{Get, Post};

        /// (case, hops used, scheme, host, status, method now, action, method
        /// after: Some only for a followed hop, None where nothing is followed)
        type Row = (
            &'static str,
            usize,
            &'static str,
            &'static str,
            u16,
            ImpersonatedMethod,
            HopAction,
            Option<ImpersonatedMethod>,
        );

        pub(super) const ROWS: [Row; 15] = [
            (
                "in-domain 301 turns a POST into a GET",
                0,
                "https",
                "www.linkedin.com",
                301,
                Post,
                Follow,
                Some(Get),
            ),
            (
                "in-domain 302 turns a POST into a GET",
                0,
                "https",
                "www.linkedin.com",
                302,
                Post,
                Follow,
                Some(Get),
            ),
            (
                "in-domain 303 turns a POST into a GET",
                0,
                "https",
                "de.linkedin.com",
                303,
                Post,
                Follow,
                Some(Get),
            ),
            (
                "in-domain 307 keeps the POST",
                0,
                "https",
                "www.linkedin.com",
                307,
                Post,
                Follow,
                Some(Post),
            ),
            (
                "in-domain 308 keeps the POST",
                0,
                "https",
                "www.linkedin.com",
                308,
                Post,
                Follow,
                Some(Post),
            ),
            (
                "in-domain 301 keeps a GET",
                0,
                "https",
                "www.linkedin.com",
                301,
                Get,
                Follow,
                Some(Get),
            ),
            (
                "off-domain hop stops for the hand-off",
                0,
                "https",
                "evil.example",
                302,
                Get,
                Stop,
                None,
            ),
            (
                "a lookalike host is off-domain",
                0,
                "https",
                "linkedin.com.evil.example",
                302,
                Get,
                Stop,
                None,
            ),
            (
                "a suffix lookalike is off-domain",
                0,
                "https",
                "notlinkedin.com",
                301,
                Get,
                Stop,
                None,
            ),
            (
                "https to http is refused",
                0,
                "http",
                "www.linkedin.com",
                302,
                Get,
                NotHttps,
                None,
            ),
            (
                "a plaintext off-domain hop is refused",
                0,
                "http",
                "evil.example",
                302,
                Get,
                NotHttps,
                None,
            ),
            (
                "a non-http scheme is refused",
                0,
                "ftp",
                "www.linkedin.com",
                302,
                Get,
                NotHttps,
                None,
            ),
            (
                "the eleventh hop is refused",
                MAX_REDIRECTS,
                "https",
                "www.linkedin.com",
                302,
                Get,
                TooManyHops,
                None,
            ),
            (
                "the cap is checked before the scheme",
                MAX_REDIRECTS,
                "http",
                "www.linkedin.com",
                302,
                Get,
                TooManyHops,
                None,
            ),
            (
                "the tenth hop is still allowed",
                MAX_REDIRECTS - 1,
                "https",
                "www.linkedin.com",
                302,
                Get,
                Follow,
                Some(Get),
            ),
        ];
    }

    /// MIK-9897.AC2, a minimal slice of curl's redirect cases as data rows:
    /// which hops are followed with credentials, which hand off without them,
    /// which are refused, and what method each status leaves (301, 302 and
    /// 303 turn a POST into a GET; 307 and 308 keep it; a plaintext hop is
    /// refused, as curl's `--proto-redir` does for https to http).
    ///
    /// The https-only rows follow curl's `--proto-redir` and the ten-hop cap
    /// follows its `--max-redirs`. The domain rows (follow in-domain, hand
    /// off elsewhere without credentials) are nab policy, not curl behaviour.
    #[test]
    fn redirect_hops_follow_curls_rules() {
        use HopAction::{Follow, NotHttps, Stop};
        for (case, hops, scheme, host, status, method, action, after) in curl_rows::ROWS {
            let status = StatusCode::from_u16(status).unwrap();
            let got = hop_action(hops, Some(scheme), Some(host));
            assert_eq!(got, action, "{case}");
            let method_after = (got == Follow).then(|| method_after(method, status));
            assert_eq!(method_after, after, "{case}");
        }
        assert_eq!(
            hop_action(0, None, Some("www.linkedin.com")),
            NotHttps,
            "no scheme"
        );
        assert_eq!(
            hop_action(0, Some("https"), None),
            Stop,
            "no host is not in-domain"
        );
    }

    #[test]
    fn each_refusal_keeps_its_own_message() {
        use HopAction::{Follow, Stop};
        assert_eq!(
            hop_action(MAX_REDIRECTS, Some("https"), Some("www.linkedin.com")).refusal(),
            Some("too many redirects")
        );
        assert_eq!(
            hop_action(0, Some("http"), Some("www.linkedin.com")).refusal(),
            Some("refusing a plaintext redirect from the impersonation client")
        );
        assert_eq!(Follow.refusal(), None);
        assert_eq!(Stop.refusal(), None);
    }

    #[tokio::test]
    async fn refuses_to_impersonate_other_hosts() {
        let err = request_impersonated(
            ImpersonatedMethod::Get,
            "https://evil.example/?linkedin.com",
            Some("li_at=secret"),
            None,
            None,
        )
        .await
        .err()
        .expect("must refuse");
        assert!(err.to_string().contains("limited to"), "{err}");
    }

    #[test]
    fn selects_chrome_137() {
        let emulation = select_emulation("https://www.linkedin.com/in/user");
        assert_eq!(emulation, Profile::Chrome137);
    }
}
