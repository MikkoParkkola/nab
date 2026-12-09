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
/// Matches the parsed host, never a substring of the URL.
pub fn needs_impersonation(url: &str) -> bool {
    url::Url::parse(url)
        .ok()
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
#[derive(Debug, Clone, Copy)]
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

    // Redirects are followed only inside the impersonation domains. An
    // off-domain hop stops here and is fetched below by the standard client.
    let redirect = rquest::redirect::Policy::custom(|attempt| {
        if attempt.previous.len() >= MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else if attempt.uri.host().is_some_and(is_impersonation_host) {
            attempt.follow()
        } else {
            attempt.stop()
        }
    });

    #[allow(
        clippy::disallowed_methods,
        reason = "the one impersonation client; trust is pinned by tls_cert_store"
    )]
    let client = rquest::Client::builder()
        .emulation(emulation_option)
        .tls_cert_store(cert_store)
        .cookie_store(true)
        .redirect(redirect)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .context("Failed to build impersonating HTTP client")?;

    // IMPORTANT: do NOT override Accept / Accept-Language / sec-ch-ua / User-Agent.
    // wreq's Chrome emulation already sets the canonical Chrome 137 versions of
    // these. Overriding them here creates a header/TLS-fingerprint mismatch that
    // LinkedIn (and others) reject with HTTP 999.
    //
    // We only ADD top-level-navigation hints that wreq does not set:
    //   - Upgrade-Insecure-Requests: every Chrome top-level nav
    //   - Sec-Fetch-User: ?1                — user-initiated nav
    //   - Cache-Control / Pragma           — cold-load nav (typed URL)
    let mut request = match method {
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
    };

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

    if let Some(next) = off_domain_redirect(&response)? {
        return fetch_off_domain(&next).await;
    }

    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("text/html")
        .to_string();

    let body = response
        .text()
        .await
        .context("Failed to read impersonated response body")?;

    Ok(ImpersonatedResponse {
        status,
        content_type,
        body,
    })
}

/// The redirect target when the redirect policy stopped at a hop that leaves
/// the impersonation domains.
fn off_domain_redirect(response: &rquest::Response) -> Result<Option<url::Url>> {
    if !response.status().is_redirection() {
        return Ok(None);
    }
    let Some(location) = response
        .headers()
        .get(rquest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
    else {
        return Ok(None);
    };
    let base = url::Url::parse(&response.uri().to_string()).context("Invalid response URI")?;
    let next = base.join(location).context("Invalid redirect Location")?;
    Ok((!next.host_str().is_some_and(is_impersonation_host)).then_some(next))
}

/// Follow an off-domain hop with the standard client: nab's enforced TLS
/// verifier, SSRF checks, and no cookies or extra headers (they belong to the
/// impersonation domain and must not cross origins).
async fn fetch_off_domain(url: &url::Url) -> Result<ImpersonatedResponse> {
    let client = crate::http_client::AcceleratedClient::new()?;
    let response = client
        .fetch_safe(
            url.as_str(),
            &crate::http_client::SafeFetchConfig::default(),
        )
        .await?;
    Ok(ImpersonatedResponse {
        status: response.status,
        content_type: response.content_type,
        body: String::from_utf8_lossy(&response.body).into_owned(),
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
