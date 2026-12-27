// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! HTTP/3 + QUIC Client
//!
//! # Status: Enabled by Default
//!
//! HTTP/3 (RFC 9114) and QUIC (RFC 9000) are finalized standards since 2022.
//! This module is enabled by default for maximum performance.
//!
//! ## Disable HTTP/3 (if needed)
//!
//! ```bash
//! cargo build --no-default-features --features cli
//! ```
//!
//! ## Benefits
//!
//! - **0-RTT**: Resume connections instantly (vs TCP+TLS handshake)
//! - **Multiplexing**: No head-of-line blocking (unlike HTTP/2 over TCP)
//! - **Connection Migration**: Seamless network changes (`WiFi` → cellular)
//! - **UDP-based**: Better performance on lossy networks

/// HTTP/3 stub when the feature is not enabled.
///
/// All methods return errors or defaults indicating the feature is unavailable.
#[cfg(not(feature = "http3"))]
pub struct Http3Client;

/// HEAD `url` and report whether its `alt-svc` header advertises HTTP/3.
/// The URL is the caller's, so the probe client is guarded (MIK-11358): the
/// probe gives `false` when it refuses the first URL or a redirect hop on the
/// checks it can make (scheme, IP literal, a configured proxy's own name, and
/// the name's local lookup where the client resolves it), or when the
/// connection's address is refused where the probe
/// resolves it. Behind a proxy that resolves names itself the probe cannot
/// see the address the proxy dials; the proxy vets that.
async fn probe_alt_svc(url: &str) -> bool {
    // The checked request path: the name is looked up off the runtime thread
    // (never a blocking lookup here) and the first URL and every hop are
    // vetted. Where this client resolves the name it connects to the address
    // that was vetted; a proxy that resolves names itself dials its own answer.
    let policy = crate::ssrf::SsrfPolicy::from_env();
    let Ok(client) = crate::http_client::AcceleratedClient::new_guarded(
        policy.clone(),
        crate::http_client::Redirects::Follow,
        &crate::http_client::Route::Environment,
    ) else {
        return false;
    };
    let options = crate::http_client::SafeRequestOptions {
        method: reqwest::Method::HEAD,
        config: crate::http_client::SafeFetchConfig {
            max_redirects: 10,
            prefer_markdown: false,
            ..crate::http_client::SafeFetchConfig::default()
        },
        ssrf_policy: policy,
        ..crate::http_client::SafeRequestOptions::default()
    };
    let Ok(resp) = client.request_safe(url, options).await else {
        return false;
    };
    resp.headers
        .iter()
        .any(|(name, value)| name.eq_ignore_ascii_case("alt-svc") && value.contains("h3"))
}

#[cfg(not(feature = "http3"))]
impl Http3Client {
    /// HTTP/3 disabled -- rebuild with default features.
    ///
    /// This binary was built without HTTP/3 support.
    /// Rebuild with: `cargo build` (http3 is default)
    pub fn new(_profile: crate::fingerprint::BrowserProfile) -> anyhow::Result<Self> {
        Err(anyhow::anyhow!(
            "HTTP/3 disabled in this build. Rebuild with default features."
        ))
    }

    /// Check if a server advertises HTTP/3 support via Alt-Svc header.
    ///
    /// Performs a HEAD request and inspects the `alt-svc` response header.
    pub async fn supports_h3(url: &str) -> bool {
        probe_alt_svc(url).await
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// HTTP/3 Implementation (when feature enabled)
// ═══════════════════════════════════════════════════════════════════════════════

#[cfg(feature = "http3")]
use std::sync::Arc;
#[cfg(feature = "http3")]
use std::time::Duration;

#[cfg(feature = "http3")]
use anyhow::{Context, Result};
#[cfg(feature = "http3")]
use bytes::Buf;
#[cfg(feature = "http3")]
use bytes::Bytes;
#[cfg(feature = "http3")]
use tracing::{debug, info};

#[cfg(feature = "http3")]
use crate::fingerprint::BrowserProfile;

#[cfg(all(test, feature = "http3"))]
mod lookup_tests;

/// HTTP/3 client with QUIC transport
#[cfg(feature = "http3")]
pub struct Http3Client {
    endpoint: quinn::Endpoint,
    profile: BrowserProfile,
}

#[cfg(feature = "http3")]
impl Http3Client {
    /// Create a new HTTP/3 client
    pub fn new(profile: BrowserProfile) -> Result<Self> {
        let tls_config = crate::tls::client_config(crate::tls::Alpn::H3);

        // Configure QUIC
        let mut transport = quinn::TransportConfig::default();
        transport.max_idle_timeout(Some(Duration::from_secs(30).try_into()?));
        transport.keep_alive_interval(Some(Duration::from_secs(5)));

        let mut client_config = quinn::ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(tls_config)?,
        ));
        client_config.transport_config(Arc::new(transport));

        // Create endpoint (bind to any available port)
        let mut endpoint = quinn::Endpoint::client("0.0.0.0:0".parse()?)?;
        endpoint.set_default_client_config(client_config);

        Ok(Self { endpoint, profile })
    }

    /// Fetch a URL using HTTP/3 over QUIC.
    ///
    /// Performs DNS resolution, establishes a QUIC connection, upgrades to
    /// HTTP/3, sends a GET request, and returns the complete response.
    pub async fn fetch(&self, url: &str) -> Result<Http3Response> {
        let uri: http::Uri = url.parse().context("Invalid URL")?;
        let host = uri.host().context("No host in URL")?;
        let port = uri.port_u16().unwrap_or(443);

        info!("HTTP/3 connecting to {}:{}", host, port);

        // DNS resolution, vetted under the SSRF policy (MIK-11358): the QUIC
        // connection goes to the address that passed. The lookup runs off the
        // runtime thread, under a deadline (MIK-11381).
        let addr = crate::ssrf::resolve_and_validate_within(
            crate::ssrf::lookup_pool(),
            host,
            port,
            &crate::ssrf::SsrfPolicy::from_env(),
            crate::ssrf::LOOKUP_DEADLINE,
        )
        .await?;

        // QUIC connection
        let connection = self
            .endpoint
            .connect(addr, host)
            .context("Failed to initiate QUIC connection")?
            .await
            .context("QUIC handshake failed")?;

        debug!(
            "QUIC connected, protocol: {:?}",
            connection.handshake_data()
        );

        // HTTP/3 layer
        let (mut driver, mut send_request) = h3::client::new(h3_quinn::Connection::new(connection))
            .await
            .context("H3 connection setup failed")?;

        // Spawn driver task
        tokio::spawn(async move {
            let err = futures::future::poll_fn(|cx| driver.poll_close(cx)).await;
            debug!("H3 driver closed: {:?}", err);
        });

        // Build request with browser-like headers
        let request = http::Request::builder()
            .method("GET")
            .uri(url)
            .header("Host", host)
            .header("User-Agent", &self.profile.user_agent)
            .header(
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header("Accept-Language", &self.profile.accept_language)
            .header("Accept-Encoding", "gzip, deflate, br")
            .body(())
            .context("Failed to build HTTP/3 request")?;

        // Send request
        let mut stream = send_request
            .send_request(request)
            .await
            .context("Failed to send HTTP/3 request")?;

        stream
            .finish()
            .await
            .context("Failed to finish HTTP/3 request stream")?;

        // Receive response
        let response = stream
            .recv_response()
            .await
            .context("Failed to receive HTTP/3 response")?;
        let status = response.status();
        let headers = response.headers().clone();

        info!(
            "HTTP/3 response: {} from {}",
            status,
            crate::http_client::loggable_url(url)
        );

        // Read body chunks, through the one reader that counts them
        let chunks = futures::stream::try_unfold(&mut stream, |stream| async move {
            let chunk = stream
                .recv_data()
                .await
                .context("Failed to read HTTP/3 response body")?;
            Ok::<_, anyhow::Error>(chunk.map(|chunk| (chunk, stream)))
        });
        let body = read_h3_body(Box::pin(chunks), crate::ssrf::DEFAULT_MAX_BODY_SIZE).await?;

        Ok(Http3Response {
            status: status.as_u16(),
            headers,
            body: Bytes::from(body),
        })
    }

    /// Check if a server advertises HTTP/3 support via Alt-Svc header.
    ///
    /// Performs a HEAD request and inspects the `alt-svc` response header.
    pub async fn supports_h3(url: &str) -> bool {
        probe_alt_svc(url).await
    }
}

/// Append one chunk to `body` (MIK-11469).
#[cfg(feature = "http3")]
fn push_chunk(body: &mut Vec<u8>, chunk: &mut impl Buf, cap: usize) -> Result<()> {
    // Judge the whole chunk before copying any segment of it, so a refused
    // chunk leaves the buffer as it was.
    if chunk.remaining() > cap.saturating_sub(body.len()) {
        return Err(crate::http_client::BodyTooLarge { cap }.into());
    }
    while chunk.has_remaining() {
        body.extend_from_slice(chunk.chunk());
        chunk.advance(chunk.chunk().len());
    }
    Ok(())
}

/// The body of an HTTP/3 answer, read from its chunks (MIK-11469).
#[cfg(feature = "http3")]
async fn read_h3_body<S, B>(mut chunks: S, cap: usize) -> Result<Vec<u8>>
where
    S: futures::Stream<Item = Result<B>> + Unpin,
    B: Buf,
{
    use futures::StreamExt;
    // Room is reserved up to 1 MiB, not the cap: a small answer must not cost
    // the full cap in memory.
    let mut body = Vec::with_capacity(cap.min(1 << 20));
    while let Some(chunk) = chunks.next().await {
        push_chunk(&mut body, &mut chunk?, cap)?;
    }
    Ok(body)
}

#[cfg(all(test, feature = "http3"))]
mod body_tests;

/// HTTP/3 response containing status, headers, and body.
#[cfg(feature = "http3")]
#[derive(Debug)]
pub struct Http3Response {
    /// HTTP status code (e.g., 200, 404).
    pub status: u16,
    /// Response headers.
    pub headers: http::HeaderMap,
    /// Response body bytes.
    pub body: Bytes,
}

#[cfg(feature = "http3")]
impl Http3Response {
    /// Decode the body as UTF-8 text.
    pub fn text(&self) -> Result<String> {
        String::from_utf8(self.body.to_vec()).context("Response body is not valid UTF-8")
    }

    /// Returns `true` if the status code is in the 2xx range.
    #[must_use]
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

#[cfg(all(test, feature = "http3"))]
mod tests {
    use super::*;
    use crate::fingerprint::chrome_profile;

    #[tokio::test]
    #[ignore = "requires live network; run explicitly with --ignored"]
    async fn test_h3_detection() {
        // Cloudflare always supports H3
        let supports = Http3Client::supports_h3("https://cloudflare.com").await;
        println!("Cloudflare H3 support: {supports}");
        // Don't assert - depends on network
    }

    #[tokio::test]
    #[ignore = "requires live network; run explicitly with --ignored"]
    async fn test_h3_fetch() {
        let profile = chrome_profile();
        let client = Http3Client::new(profile).unwrap();

        // Try Cloudflare (known H3 support)
        match client.fetch("https://cloudflare.com").await {
            Ok(resp) => {
                println!("H3 Status: {}", resp.status);
                assert!(resp.is_success());
            }
            Err(e) => {
                println!("H3 fetch failed (may be network): {e}");
            }
        }
    }

    #[test]
    fn test_response_is_success_2xx() {
        let resp = Http3Response {
            status: 200,
            headers: http::HeaderMap::new(),
            body: Bytes::from("ok"),
        };
        assert!(resp.is_success());

        let resp_204 = Http3Response {
            status: 204,
            headers: http::HeaderMap::new(),
            body: Bytes::new(),
        };
        assert!(resp_204.is_success());
    }

    #[test]
    fn test_response_is_success_non_2xx() {
        let resp_404 = Http3Response {
            status: 404,
            headers: http::HeaderMap::new(),
            body: Bytes::from("not found"),
        };
        assert!(!resp_404.is_success());

        let resp_500 = Http3Response {
            status: 500,
            headers: http::HeaderMap::new(),
            body: Bytes::new(),
        };
        assert!(!resp_500.is_success());

        let resp_301 = Http3Response {
            status: 301,
            headers: http::HeaderMap::new(),
            body: Bytes::new(),
        };
        assert!(!resp_301.is_success());
    }

    #[test]
    fn test_response_text_valid_utf8() {
        let resp = Http3Response {
            status: 200,
            headers: http::HeaderMap::new(),
            body: Bytes::from("Hello, world!"),
        };
        assert_eq!(resp.text().unwrap(), "Hello, world!");
    }

    #[test]
    fn test_response_text_invalid_utf8() {
        let resp = Http3Response {
            status: 200,
            headers: http::HeaderMap::new(),
            body: Bytes::from_static(&[0xff, 0xfe]),
        };
        assert!(resp.text().is_err());
    }

    #[tokio::test]
    async fn test_client_creation() {
        let profile = chrome_profile();
        let client = Http3Client::new(profile);
        assert!(
            client.is_ok(),
            "Http3Client::new failed: {:?}",
            client.err()
        );
    }
}

#[cfg(test)]
mod probe_tests {
    use super::probe_alt_svc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    /// The probe looks a name up without holding the runtime thread. A helper
    /// task on this single-threaded runtime can only run while the probe is
    /// awaiting; it waits for the lookup to start, records that it still ran
    /// then, and lets the lookup answer (a loopback address, which no policy
    /// permits, so the probe says `false`). A probe that blocked the thread
    /// would end at the lookup's own deadline first, and the flag would stay
    /// unset.
    #[tokio::test]
    async fn the_probe_does_not_hold_the_runtime_while_a_name_is_looked_up() {
        let host = "held-h3.mik11415.test";
        let gate =
            crate::ssrf::test_lookup::register_gated(host, vec!["127.0.0.1".parse().unwrap()]);
        let ran_meanwhile = Arc::new(AtomicBool::new(false));
        let helper = tokio::spawn({
            let gate = gate.clone();
            let ran = Arc::clone(&ran_meanwhile);
            async move {
                for _ in 0..5000 {
                    if gate.started() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
                ran.store(gate.started() && !gate.finished(), Ordering::SeqCst);
                gate.release();
            }
        });

        let supported = probe_alt_svc(&format!("http://{host}/")).await;
        helper.await.unwrap();

        assert!(!supported, "a private answer is refused");
        assert!(
            ran_meanwhile.load(Ordering::SeqCst),
            "the runtime was held by the lookup"
        );
    }
}
