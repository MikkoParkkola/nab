// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11380: a request over the guarded Tor client never resolves a name
//! here and never connects on its own. A SOCKS5 fixture on an ephemeral port
//! stands in for Tor ([`AcceleratedClient::new_guarded_tor_at`]), so no test
//! needs port 9050.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

/// A SOCKS5 server that records the host of every CONNECT. Given an `origin`
/// it tunnels each connection there, whatever name was asked for; without
/// one it refuses every connection.
struct Socks {
    url: String,
    hosts: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Socks {
    async fn start(origin: Option<SocketAddr>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("socks5h://{}", listener.local_addr().unwrap());
        let hosts = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&hosts);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, Arc::clone(&seen), origin));
            }
        });
        Self { url, hosts, task }
    }

    fn hosts(&self) -> Vec<String> {
        self.hosts.lock().unwrap().clone()
    }
}

impl Drop for Socks {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(
    mut stream: tokio::net::TcpStream,
    hosts: Arc<Mutex<Vec<String>>>,
    origin: Option<SocketAddr>,
) -> std::io::Result<()> {
    let mut head = [0_u8; 2];
    stream.read_exact(&mut head).await?;
    let mut methods = vec![0_u8; usize::from(head[1])];
    stream.read_exact(&mut methods).await?;
    stream.write_all(&[5, 0]).await?;
    let mut request = [0_u8; 4];
    stream.read_exact(&mut request).await?;
    let host = match request[3] {
        3 => {
            let mut len = [0_u8; 1];
            stream.read_exact(&mut len).await?;
            let mut name = vec![0_u8; usize::from(len[0])];
            stream.read_exact(&mut name).await?;
            String::from_utf8_lossy(&name).into_owned()
        }
        1 => {
            let mut ip = [0_u8; 4];
            stream.read_exact(&mut ip).await?;
            std::net::Ipv4Addr::from(ip).to_string()
        }
        _ => "<other>".to_owned(),
    };
    let mut port = [0_u8; 2];
    stream.read_exact(&mut port).await?;
    hosts.lock().unwrap().push(host);
    let Some(origin) = origin else {
        return stream.write_all(&[5, 1, 0, 1, 0, 0, 0, 0, 0, 0]).await;
    };
    let mut upstream = tokio::net::TcpStream::connect(origin).await?;
    stream.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    tokio::io::copy_bidirectional(&mut stream, &mut upstream)
        .await
        .map(|_| ())
}

/// An origin that answers its first request with a redirect to `location`
/// and every later one with a small page.
async fn origin_redirecting_to(location: Option<&'static str>) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut served = 0_usize;
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = Vec::new();
            let mut buf = [0_u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let response = match location {
                Some(location) if served == 0 => format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\
                     Connection: close\r\n\r\n"
                ),
                _ => "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\
                      Connection: close\r\n\r\nok"
                    .to_owned(),
            };
            served += 1;
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    addr
}

fn tor_client(socks: &Socks) -> AcceleratedClient {
    AcceleratedClient::new_guarded_tor_at(SsrfPolicy::deny_all(), Redirects::Follow, &socks.url)
        .expect("guarded Tor client")
}

async fn send(client: &AcceleratedClient, url: &str) -> Result<SafeFetchResponse> {
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        client.request_safe(url, SafeRequestOptions::default()),
    )
    .await
    .expect("the request ends")
}

/// RED: fails on main (`request_safe` resolves the name here first, which
/// fails for a `.invalid` name before anything reaches SOCKS).
#[tokio::test]
async fn a_tor_request_hands_the_hostname_to_the_socks_server() {
    // A page with no redirect: the one name asked for is the only one SOCKS sees.
    let origin = origin_redirecting_to(None).await;
    let socks = Socks::start(Some(origin)).await;
    let _ = send(&tor_client(&socks), "http://tor-dns-test.invalid/").await;
    assert_eq!(socks.hosts(), vec!["tor-dns-test.invalid".to_owned()]);
}

/// RED: fails on main (neither name reaches SOCKS).
#[tokio::test]
async fn a_tor_redirect_to_a_hostname_is_not_resolved_here_either() {
    let origin = origin_redirecting_to(Some("http://redirect-target.invalid/")).await;
    let socks = Socks::start(Some(origin)).await;
    let response = send(&tor_client(&socks), "http://first-hop.invalid/").await;
    assert_eq!(
        socks.hosts(),
        vec![
            "first-hop.invalid".to_owned(),
            "redirect-target.invalid".to_owned()
        ]
    );
    assert!(response.is_ok(), "{:?}", response.err());
}

/// RED: fails on main (the name never reaches SOCKS, so there is no attempt
/// to compare with).
#[tokio::test]
async fn a_refused_socks_connection_is_an_error_after_one_attempt_through_socks() {
    let socks = Socks::start(None).await;
    let response = send(&tor_client(&socks), "http://refused-test.invalid/").await;
    assert!(response.is_err(), "a refused Tor connection is an error");
    assert_eq!(socks.hosts(), vec!["refused-test.invalid".to_owned()]);
}

/// GUARD: passes on main already (a literal is checked before any send).
#[tokio::test]
async fn ip_literals_and_schemes_are_still_checked_under_tor() {
    let socks = Socks::start(None).await;
    let client = tor_client(&socks);
    for url in [
        "http://127.0.0.1/",
        "http://169.254.169.254/latest/meta-data/",
        "ftp://example.invalid/",
    ] {
        assert!(send(&client, url).await.is_err(), "{url} must be refused");
    }
    assert!(
        socks.hosts().is_empty(),
        "nothing is sent for a refused URL"
    );
}

/// An origin whose `/start` redirects to `/next` and sets a cookie, and whose
/// `/next` answers 200 only to a request that carries that cookie (403 else).
async fn origin_needing_the_cookie() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = Vec::new();
            let mut buf = [0_u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let text = String::from_utf8_lossy(&request).to_lowercase();
            let response = if text.starts_with("get /start ") {
                "HTTP/1.1 302 Found\r\nLocation: /next\r\nSet-Cookie: sid=tor1; Path=/\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            } else if text.contains("cookie: sid=tor1") {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
            } else {
                "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            };
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    addr
}

/// A cookie set by a redirect hop over Tor is sent on the next hop of the same
/// chain: the Tor client goes through the same per-chain cookie jar as every
/// guarded client (PR 569). Passes only with that change; before it the second
/// hop carried no cookie and was refused.
#[tokio::test]
async fn a_cookie_set_by_a_tor_redirect_hop_is_sent_on_the_next_hop() {
    let origin = origin_needing_the_cookie().await;
    let socks = Socks::start(Some(origin)).await;
    let response = send(&tor_client(&socks), "http://cookie-hop.example/start").await;
    let response = response.expect("the chain ends in a 200");
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(
        socks.hosts(),
        vec![
            "cookie-hop.example".to_owned(),
            "cookie-hop.example".to_owned()
        ]
    );
}

/// MIK-11484 OPAQ.3: a client from the public `with_tor_proxy()` makes no
/// name lookup on this machine when it sends on the checked path, as the
/// guarded Tor client makes none. Fails on the base: that constructor records
/// no Tor guard, so one lookup happens before the proxy is tried. Only the
/// lookup count is asserted, so it does not matter whether anything listens
/// on the constructor's own proxy port.
#[tokio::test]
async fn the_with_tor_proxy_client_makes_no_local_name_lookup() {
    let answer: std::net::IpAddr = "93.184.216.34".parse().unwrap();
    let lookups = crate::ssrf::test_lookup::register(
        "tor-dns-leak.test",
        std::time::Duration::from_millis(0),
        vec![answer],
    );
    let client = AcceleratedClient::with_tor_proxy().expect("Tor client");
    let _ = send(&client, "http://tor-dns-leak.test/").await;
    assert_eq!(
        lookups.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the name was resolved on this machine"
    );
}

/// MIK-11484 OPAQ.3: the client from `with_tor_proxy()` is the guarded kind:
/// it records the Tor guard (no name lookup on the checked path) and has a
/// transport record, which gives the checked path a cookie jar per redirect
/// chain (`request_safe_hops_with`: `safe_client_config.is_some()`). The
/// behaviours themselves are pinned by the tests above and by
/// `a_cookie_a_redirect_sets_reaches_the_next_hop`.
#[test]
fn the_with_tor_proxy_client_is_the_guarded_tor_client() {
    let client = AcceleratedClient::with_tor_proxy().expect("Tor client");
    assert!(client.tor_guard().is_some(), "no Tor guard recorded");
    assert!(
        client.safe_client_config.is_some(),
        "no transport record: the checked path keeps no cookie jar per chain"
    );
}

/// MIK-11484 OPAQ.3: the client from `with_tor_proxy()` still refuses a
/// private IP-literal target on the checked path, before anything is sent,
/// as the guarded Tor client does for any literal. Passes on the base too.
#[tokio::test]
async fn the_with_tor_proxy_client_refuses_a_private_literal() {
    let client = AcceleratedClient::with_tor_proxy().expect("Tor client");
    let error = send(&client, "http://10.0.0.7/")
        .await
        .expect_err("a private literal is refused");
    assert!(error.to_string().contains("SSRF blocked"), "{error}");
}
