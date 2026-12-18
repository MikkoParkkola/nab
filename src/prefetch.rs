//! Prefetch & Early Hints (103)
//!
//! Features:
//! - Preconnect: a checked HEAD to a host, once (no connection is kept)
//! - Early Hints (103): Preload resources before response
//! - Link prefetching from HTML

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use reqwest::Method;
use tokio::sync::RwLock;
use tracing::{debug, info};

use crate::http_client::{AcceleratedClient, SafeFetchConfig, SafeRequestOptions};

/// Prefetch manager: sends a checked HEAD to a host and remembers that an
/// HTTP response came back.
///
/// A preconnect sends one HEAD request through the checked request path and
/// keeps no connection for later requests (every checked request builds its
/// own client), so it does not warm a connection pool; the operating system
/// may cache the host's name lookup. A response means one was received on the
/// configured route: through an HTTP proxy the proxy may have supplied it.
#[deprecated(
    note = "preconnect sends a checked HEAD on the configured route and keeps no connection for later requests; send an ordinary request instead; removal is proposed for the next breaking release"
)]
pub struct PrefetchManager {
    /// Hosts for which a preconnect received an HTTP response.
    warmed: Arc<RwLock<HashSet<String>>>,
    /// HTTP client the checked HEAD requests go through.
    client: AcceleratedClient,
}

#[allow(
    deprecated,
    reason = "MIK-11472: the type's own impl uses it until the removal PR deletes both"
)]
impl PrefetchManager {
    /// Create new prefetch manager
    pub fn new() -> Result<Self> {
        Ok(Self {
            warmed: Arc::new(RwLock::new(HashSet::new())),
            client: AcceleratedClient::new_guarded(
                crate::ssrf::SsrfPolicy::from_env(),
                crate::http_client::Redirects::Follow,
                &crate::http_client::Route::Environment,
            )?,
        })
    }

    /// Send a checked HEAD request to `host` and remember that an HTTP
    /// response was received on the configured route.
    ///
    /// The first URL is checked under the client's SSRF policy before anything
    /// is sent; a host the policy denies is refused with an error and is not
    /// remembered. No redirect is followed, and no connection is kept for
    /// later requests. Returns how long the check took.
    pub async fn preconnect(&self, host: &str) -> Result<Duration> {
        let start = Instant::now();

        // Check if already answered
        {
            let warmed = self.warmed.read().await;
            if warmed.contains(host) {
                debug!("Host already answered: {}", host);
                return Ok(Duration::ZERO);
            }
        }

        info!("Preconnecting to {}", host);

        let url = if host.starts_with("http") {
            host.to_string()
        } else {
            format!("https://{host}")
        };

        // One light HEAD, sent through the checked path under the client's own
        // SSRF policy, so the first URL is vetted before any byte leaves, on an
        // awaited lookup. Pinning to the approved address holds only where nab
        // does the name resolution (a direct route, socks4 and socks5
        // proxies). An http, https or socks5h proxy resolves the name on its
        // own side, and for Tor only the scheme and a literal IP are vetted.
        // Redirects are not followed.
        let options = SafeRequestOptions {
            method: Method::HEAD,
            config: SafeFetchConfig {
                max_redirects: 0,
                prefer_markdown: false,
                ..SafeFetchConfig::default()
            },
            ssrf_policy: self.client.ssrf_policy_or_env(),
            ..SafeRequestOptions::default()
        };
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            self.client.request_safe(&url, options),
        )
        .await
        .map_err(|_| anyhow::anyhow!("timed out after 5 s"))
        .and_then(|sent| sent)
        .with_context(|| format!("Preconnect HEAD request failed for {host}"))?;

        let elapsed = start.elapsed();

        // Remember that an HTTP response was received
        {
            let mut warmed = self.warmed.write().await;
            warmed.insert(host.to_string());
        }

        info!(
            "Preconnected to {} in {:?} (status: {})",
            host, elapsed, response.status
        );

        Ok(elapsed)
    }

    /// Preconnect to multiple hosts in parallel
    pub async fn preconnect_many(&self, hosts: &[&str]) -> Vec<(String, Result<Duration>)> {
        let futures: Vec<_> = hosts
            .iter()
            .map(|host| {
                let host = (*host).to_string();
                let manager = self;
                async move { (host.clone(), manager.preconnect(&host).await) }
            })
            .collect();

        futures::future::join_all(futures).await
    }

    /// Whether a preconnect to `host` received an HTTP response on the
    /// configured route (a connection is not kept ready, and through an HTTP
    /// proxy the response may come from the proxy).
    pub async fn is_warmed(&self, host: &str) -> bool {
        self.warmed.read().await.contains(host)
    }

    /// Forget which hosts received a response
    pub async fn clear(&self) {
        self.warmed.write().await.clear();
    }
}

#[allow(
    deprecated,
    reason = "MIK-11472: the type's own impl uses it until the removal PR deletes both"
)]
impl Default for PrefetchManager {
    fn default() -> Self {
        Self::new().expect("Failed to create prefetch manager")
    }
}

/// Early Hints (103) response parser.
///
/// Early Hints (RFC 8297) allow servers to send Link headers before the
/// final response, enabling clients to preload resources (stylesheets,
/// scripts, fonts) or preconnect to origins in parallel with server
/// processing.
#[derive(Debug, Clone)]
pub struct EarlyHints {
    /// Parsed link entries from one or more Link headers.
    pub links: Vec<EarlyHintLink>,
}

/// A single parsed Link header entry.
#[derive(Debug, Clone)]
pub struct EarlyHintLink {
    /// Target URL of the link.
    pub url: String,
    /// Link relation type (`preload`, `preconnect`, `dns-prefetch`, etc.).
    pub rel: String,
    /// `as` attribute indicating resource type (`script`, `style`, `image`, `font`).
    pub as_type: Option<String>,
    /// `crossorigin` attribute value (`anonymous` or `use-credentials`).
    pub crossorigin: Option<String>,
}

impl EarlyHints {
    /// Parse Early Hints from Link headers
    ///
    /// Format: `<url>; rel=preload; as=script`
    #[must_use]
    pub fn parse(link_headers: &[&str]) -> Self {
        let mut links = Vec::new();

        for header in link_headers {
            if let Some(link) = Self::parse_link(header) {
                links.push(link);
            }
        }

        Self { links }
    }

    fn parse_link(header: &str) -> Option<EarlyHintLink> {
        // Parse: <url>; rel=preload; as=script; crossorigin
        let parts: Vec<&str> = header.split(';').map(str::trim).collect();

        if parts.is_empty() {
            return None;
        }

        // Extract URL
        let url = parts[0].trim_start_matches('<').trim_end_matches('>');
        if url.is_empty() {
            return None;
        }

        let mut rel = String::new();
        let mut as_type = None;
        let mut crossorigin = None;

        for part in parts.iter().skip(1) {
            let kv: Vec<&str> = part.splitn(2, '=').collect();
            if kv.is_empty() {
                continue;
            }

            let key = kv[0].trim().to_lowercase();
            let value = kv.get(1).map(|v| v.trim().trim_matches('"').to_string());

            match key.as_str() {
                "rel" => rel = value.unwrap_or_default(),
                "as" => as_type = value,
                "crossorigin" => crossorigin = value.or(Some("anonymous".to_string())),
                _ => {}
            }
        }

        if rel.is_empty() {
            return None;
        }

        Some(EarlyHintLink {
            url: url.to_string(),
            rel,
            as_type,
            crossorigin,
        })
    }

    /// Get all preload hints
    #[must_use]
    pub fn preloads(&self) -> Vec<&EarlyHintLink> {
        self.links.iter().filter(|l| l.rel == "preload").collect()
    }

    /// Get all preconnect hints
    #[must_use]
    pub fn preconnects(&self) -> Vec<&EarlyHintLink> {
        self.links
            .iter()
            .filter(|l| l.rel == "preconnect")
            .collect()
    }

    /// Get all dns-prefetch hints
    #[must_use]
    pub fn dns_prefetches(&self) -> Vec<&EarlyHintLink> {
        self.links
            .iter()
            .filter(|l| l.rel == "dns-prefetch")
            .collect()
    }
}

/// Extract link hints from HTML
///
/// Parses `<link rel="preconnect">`, `<link rel="dns-prefetch">`, etc.
#[must_use]
pub fn extract_link_hints(html: &str) -> Vec<EarlyHintLink> {
    let mut links = Vec::new();

    // Simple regex-free parsing for link tags
    let html_lower = html.to_lowercase();
    let mut pos = 0;

    while let Some(start) = html_lower[pos..].find("<link") {
        let abs_start = pos + start;
        if let Some(end) = html_lower[abs_start..].find('>') {
            let tag = &html[abs_start..=(abs_start + end)];

            // Extract href
            let href = extract_attr(tag, "href");
            let rel = extract_attr(tag, "rel");
            let as_type = extract_attr(tag, "as");
            let crossorigin = extract_attr(tag, "crossorigin");

            if let (Some(url), Some(rel)) = (href, rel)
                && (rel.contains("preconnect")
                    || rel.contains("dns-prefetch")
                    || rel.contains("preload")
                    || rel.contains("prefetch"))
            {
                links.push(EarlyHintLink {
                    url,
                    rel,
                    as_type,
                    crossorigin,
                });
            }

            pos = abs_start + end + 1;
        } else {
            break;
        }
    }

    links
}

fn extract_attr(tag: &str, attr: &str) -> Option<String> {
    let pattern = format!("{attr}=");
    if let Some(start) = tag.to_lowercase().find(&pattern) {
        let after_eq = &tag[start + pattern.len()..];
        let quote = after_eq.chars().next()?;
        if quote == '"' || quote == '\'' {
            let content = &after_eq[1..];
            if let Some(end) = content.find(quote) {
                return Some(content[..end].to_string());
            }
        } else {
            // Unquoted value (ends at space or >)
            let end = after_eq
                .find(|c: char| c.is_whitespace() || c == '>')
                .unwrap_or(after_eq.len());
            return Some(after_eq[..end].to_string());
        }
    }
    None
}

#[cfg(test)]
// MIK-11472: these tests pin the safe behaviour of a deprecated type that stays
// public until the next breaking release; the removal PR deletes them and this
// attribute together.
#[allow(deprecated)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_link_header() {
        let headers = vec![
            "</style.css>; rel=preload; as=style",
            "</script.js>; rel=preload; as=script; crossorigin",
            "<https://cdn.example.com>; rel=preconnect",
        ];

        let hints = EarlyHints::parse(&headers);
        assert_eq!(hints.links.len(), 3);
        assert_eq!(hints.preloads().len(), 2);
        assert_eq!(hints.preconnects().len(), 1);
    }

    #[test]
    fn test_parse_link_header_empty() {
        let headers: Vec<&str> = vec![];
        let hints = EarlyHints::parse(&headers);
        assert!(hints.links.is_empty());
    }

    #[test]
    fn test_parse_link_header_missing_rel() {
        let headers = vec!["</style.css>; as=style"];
        let hints = EarlyHints::parse(&headers);
        assert!(hints.links.is_empty(), "link without rel should be skipped");
    }

    #[test]
    fn test_parse_link_header_empty_url() {
        let headers = vec!["<>; rel=preload"];
        let hints = EarlyHints::parse(&headers);
        assert!(hints.links.is_empty(), "empty URL should be skipped");
    }

    #[test]
    fn test_parse_link_header_quoted_values() {
        let headers =
            vec!["</font.woff2>; rel=\"preload\"; as=\"font\"; crossorigin=\"anonymous\""];
        let hints = EarlyHints::parse(&headers);
        assert_eq!(hints.links.len(), 1);
        assert_eq!(hints.links[0].rel, "preload");
        assert_eq!(hints.links[0].as_type.as_deref(), Some("font"));
        assert_eq!(hints.links[0].crossorigin.as_deref(), Some("anonymous"));
    }

    #[test]
    fn test_parse_link_header_crossorigin_bare() {
        let headers = vec!["</script.js>; rel=preload; crossorigin"];
        let hints = EarlyHints::parse(&headers);
        assert_eq!(hints.links.len(), 1);
        assert_eq!(
            hints.links[0].crossorigin.as_deref(),
            Some("anonymous"),
            "bare crossorigin should default to 'anonymous'"
        );
    }

    #[test]
    fn test_dns_prefetches() {
        let headers = vec![
            "<//cdn.example.com>; rel=dns-prefetch",
            "<//img.example.com>; rel=dns-prefetch",
            "<https://api.example.com>; rel=preconnect",
        ];
        let hints = EarlyHints::parse(&headers);
        assert_eq!(hints.dns_prefetches().len(), 2);
        assert_eq!(hints.preconnects().len(), 1);
    }

    #[test]
    fn test_extract_link_hints() {
        let html = r#"
            <head>
                <link rel="preconnect" href="https://fonts.googleapis.com">
                <link rel="dns-prefetch" href="//cdn.example.com">
                <link rel="preload" href="/main.js" as="script">
                <link rel="stylesheet" href="/style.css">
            </head>
        "#;

        let hints = extract_link_hints(html);
        assert_eq!(hints.len(), 3); // preconnect, dns-prefetch, preload (not stylesheet)
    }

    #[test]
    fn test_extract_link_hints_empty_html() {
        let hints = extract_link_hints("");
        assert!(hints.is_empty());
    }

    #[test]
    fn test_extract_link_hints_no_link_tags() {
        let html = "<html><head><title>Test</title></head><body></body></html>";
        let hints = extract_link_hints(html);
        assert!(hints.is_empty());
    }

    #[test]
    fn test_extract_link_hints_prefetch_rel() {
        let html = r#"<link rel="prefetch" href="/next-page.js">"#;
        let hints = extract_link_hints(html);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].rel, "prefetch");
    }

    #[test]
    fn test_extract_link_hints_with_crossorigin() {
        let html = r#"<link rel="preload" href="/font.woff2" as="font" crossorigin="anonymous">"#;
        let hints = extract_link_hints(html);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].crossorigin.as_deref(), Some("anonymous"));
        assert_eq!(hints[0].as_type.as_deref(), Some("font"));
    }

    #[test]
    fn test_extract_attr_unquoted() {
        let tag = r"<link rel=preconnect href=https://cdn.example.com>";
        assert_eq!(extract_attr(tag, "rel"), Some("preconnect".to_string()));
        assert_eq!(
            extract_attr(tag, "href"),
            Some("https://cdn.example.com".to_string())
        );
    }

    #[test]
    fn test_extract_attr_missing() {
        let tag = r#"<link rel="preconnect" href="https://cdn.example.com">"#;
        assert_eq!(extract_attr(tag, "as"), None);
    }

    #[tokio::test]
    async fn test_is_warmed_unknown_host() {
        let manager = PrefetchManager::new().unwrap();
        assert!(!manager.is_warmed("never-connected.example.com").await);
    }

    #[tokio::test]
    async fn test_clear_removes_warmed_state() {
        let manager = PrefetchManager::new().unwrap();

        // Manually insert into warmed set (no network needed)
        {
            let mut warmed = manager.warmed.write().await;
            warmed.insert("test-host.example.com".to_string());
        }
        assert!(manager.is_warmed("test-host.example.com").await);

        // Clear should remove it
        manager.clear().await;
        assert!(
            !manager.is_warmed("test-host.example.com").await,
            "cleared host should no longer be warmed"
        );
    }

    #[tokio::test]
    async fn test_preconnect_already_warmed_returns_zero() {
        let manager = PrefetchManager::new().unwrap();

        // Pre-warm without network
        {
            let mut warmed = manager.warmed.write().await;
            warmed.insert("pre-warmed.example.com".to_string());
        }

        // Second preconnect should be instant (already warmed)
        let result = manager.preconnect("pre-warmed.example.com").await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), Duration::ZERO);
    }

    /// A listener standing in for the proxy that counts the connections made
    /// to it and closes each at once.
    async fn counting_proxy() -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind proxy");
        let addr = listener.local_addr().expect("proxy address");
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                drop(stream);
            }
        });
        (addr, seen)
    }

    /// A manager whose requests go through `proxy`, under the default policy.
    fn manager_through(proxy: std::net::SocketAddr) -> PrefetchManager {
        PrefetchManager {
            warmed: Arc::new(RwLock::new(HashSet::new())),
            client: AcceleratedClient::new_guarded(
                crate::ssrf::SsrfPolicy::deny_all(),
                crate::http_client::Redirects::Follow,
                &crate::http_client::Route::Proxy(format!("http://{proxy}")),
            )
            .expect("guarded client"),
        }
    }

    /// MIK-11415: the first URL of a preconnect is checked before anything is
    /// sent. A host the SSRF policy denies reaches the proxy never, whether it
    /// is an address literal or a name the (test) lookup answers with a
    /// private address. RED before: the HEAD goes out through the client's
    /// bare `inner()` request, which checks redirect hops only.
    #[tokio::test]
    async fn preconnect_refuses_a_denied_first_url_on_a_proxy_route() {
        crate::ssrf::test_lookup::register(
            "internal-prefetch.test",
            Duration::ZERO,
            vec![std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 5))],
        );
        for host in [
            "http://10.0.0.1/",
            "http://[::1]/",
            "internal-prefetch.test",
        ] {
            let (proxy, seen) = counting_proxy().await;
            let manager = manager_through(proxy);
            let result = manager.preconnect(host).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            let error = format!("{:#}", result.expect_err("refused"));
            assert!(error.contains("SSRF blocked"), "{host}: {error}");
            assert_eq!(
                seen.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "{host}: nothing reached the proxy"
            );
            assert!(!manager.is_warmed(host).await, "{host}: not marked warmed");
        }
    }

    /// A proxy standing in for a server: it answers every request with `reply`
    /// and records each request line. Returns its address and the lines.
    async fn answering_proxy(
        reply: &'static str,
    ) -> (std::net::SocketAddr, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind proxy");
        let addr = listener.local_addr().expect("proxy address");
        let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let record = Arc::clone(&lines);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let record = Arc::clone(&record);
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut chunk = [0_u8; 512];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let text = String::from_utf8_lossy(&head);
                    record
                        .lock()
                        .unwrap()
                        .push(text.lines().next().unwrap_or_default().to_owned());
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });
        (addr, lines)
    }

    /// GUARD (green before and after): an allowed first URL is sent as a HEAD,
    /// a 200 is the answer, and the host is marked as answered.
    #[tokio::test]
    async fn preconnect_answers_an_allowed_host_with_one_head() {
        let (proxy, lines) =
            answering_proxy("HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        let manager = manager_through(proxy);
        let host = "http://93.184.216.34/";
        manager.preconnect(host).await.expect("answered");
        assert!(manager.is_warmed(host).await);
        let lines = lines.lock().unwrap().clone();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("HEAD "), "{lines:?}");
    }

    /// A warming HEAD does not follow a redirect: the first answer is the
    /// answer. RED before: the client follows it and sends a second request.
    #[tokio::test]
    async fn preconnect_does_not_follow_a_redirect() {
        let (proxy, lines) = answering_proxy(
            "HTTP/1.1 302 Found\r\nLocation: http://93.184.216.35/next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        let manager = manager_through(proxy);
        let host = "http://93.184.216.34/";
        manager.preconnect(host).await.expect("answered");
        tokio::time::sleep(Duration::from_millis(200)).await;
        let lines = lines.lock().unwrap().clone();
        assert_eq!(lines.len(), 1, "followed the redirect: {lines:?}");
    }

    /// The policy is the client's own, not the environment's. A client built
    /// to allow private addresses sends a preconnect to one (the environment
    /// default denies it). Not RED on this head: it fails on 1f068f6f and
    /// 36c66c17, where preconnect read the environment's policy directly.
    #[tokio::test]
    async fn preconnect_follows_the_clients_policy_not_the_environments() {
        let (proxy, seen) = counting_proxy().await;
        let manager = PrefetchManager {
            warmed: Arc::new(RwLock::new(HashSet::new())),
            client: AcceleratedClient::new_guarded(
                crate::ssrf::SsrfPolicy::deny_all().with_allow_private(true),
                crate::http_client::Redirects::Follow,
                &crate::http_client::Route::Proxy(format!("http://{proxy}")),
            )
            .expect("guarded client"),
        };
        let _ = manager.preconnect("http://10.0.0.1/").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// GUARD (green before and after): a first URL the policy allows still
    /// goes to the proxy.
    #[tokio::test]
    async fn preconnect_sends_an_allowed_first_url_to_the_proxy() {
        let (proxy, seen) = counting_proxy().await;
        let manager = manager_through(proxy);
        let _ = manager.preconnect("http://93.184.216.34/").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
