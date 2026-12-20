//! MIK-11415 PROXY.15: where a proxy resolves names itself (`http://`,
//! `https://`, `socks5h://`) no name is looked up on this machine: the answer
//! would decide nothing and the lookup tells the local resolver which site is
//! being fetched. Where the client resolves the name (`socks5://`, a direct
//! connection) exactly one lookup is made. Each name answers with a private
//! address, so a request that does look the name up ends at the address check
//! without opening a connection; one that does not goes on to the proxy,
//! which is a closed port here.

use std::sync::atomic::Ordering;
use std::time::Duration;

use super::*;

/// A proxy address nothing listens on: a request that reaches it fails to connect.
const CLOSED_PORT: &str = "127.0.0.1:1";

/// How a recording proxy greets a client.
#[derive(Clone, Copy)]
enum Speaks {
    Http,
    Socks5,
    Socks4,
}

/// A loopback proxy that records what each client asks it for, as lossy
/// text (a host name travels as plain bytes in all three protocols), then
/// refuses the connection.
struct Recorder {
    address: String,
    asked: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl Recorder {
    async fn start(speaks: Speaks) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = std::sync::Arc::clone(&asked);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buffer = [0_u8; 1024];
                let mut read = stream.read(&mut buffer).await.unwrap_or(0);
                if matches!(speaks, Speaks::Socks5) {
                    let _ = stream.write_all(&[5, 0]).await;
                    read = stream.read(&mut buffer).await.unwrap_or(0);
                }
                log.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buffer[..read]).into_owned());
                let refusal: &[u8] = match speaks {
                    Speaks::Http => b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n",
                    Speaks::Socks5 => &[5, 1, 0, 1, 0, 0, 0, 0, 0, 0],
                    Speaks::Socks4 => &[0, 0x5b, 0, 0, 0, 0, 0, 0],
                };
                let _ = stream.write_all(refusal).await;
            }
        });
        Self { address, asked }
    }

    /// Whether any client asked for `host`.
    fn was_asked_for(&self, host: &str) -> bool {
        self.asked
            .lock()
            .unwrap()
            .iter()
            .any(|text| text.contains(host))
    }
}

fn client_on(proxy: &str) -> AcceleratedClient {
    AcceleratedClient::new_guarded(
        SsrfPolicy::deny_all(),
        Redirects::Follow,
        &Route::Proxy(proxy.to_owned()),
    )
    .unwrap()
}

fn private() -> Vec<std::net::IpAddr> {
    vec!["10.9.8.7".parse().unwrap()]
}

/// What a checked request to `host` did: how many names were looked up here,
/// and whether the address policy refused it.
async fn request(client: &AcceleratedClient, host: &str) -> (usize, bool) {
    let lookups = ssrf::test_lookup::register(host, Duration::ZERO, private());
    let result = client
        .request_safe(&format!("http://{host}/"), SafeRequestOptions::default())
        .await;
    let refused = result
        .as_ref()
        .err()
        .is_some_and(|error| format!("{error:#}").contains("are in denied ranges"));
    (lookups.load(Ordering::SeqCst), refused)
}

/// A request through a recording proxy that resolves names itself: nothing is
/// looked up here, the address policy does not judge the name, and the proxy
/// is asked for the name.
async fn assert_left_to_the_proxy(scheme: &str, speaks: Speaks, host: &str) {
    let recorder = Recorder::start(speaks).await;
    let client = client_on(&format!("{scheme}://{}", recorder.address));
    let (lookups, refused) = request(&client, host).await;
    assert_eq!(lookups, 0, "{scheme}: a name was looked up on this machine");
    assert!(!refused, "{scheme}: the name was judged on a local answer");
    assert!(
        recorder.was_asked_for(host),
        "{scheme}: the proxy was not asked for the name"
    );
}

#[tokio::test]
async fn a_socks5h_proxy_resolves_the_name_so_nothing_is_looked_up_here() {
    assert_left_to_the_proxy("socks5h", Speaks::Socks5, "proxy-resolves-socks5h.test").await;
}

/// What stays checked behind a proxy that resolves names itself: an IP
/// literal in a private range is refused before anything is sent. Passes
/// before and after (a pin).
#[tokio::test]
async fn a_private_ip_literal_is_still_refused_behind_a_resolving_proxy() {
    for proxy in ["socks5h", "http"] {
        let client = client_on(&format!("{proxy}://{CLOSED_PORT}"));
        let error = client
            .request_safe("http://10.9.8.7/", SafeRequestOptions::default())
            .await
            .expect_err("a private literal is refused");
        assert!(
            format!("{error:#}").contains("denied range"),
            "{proxy}: refused for another reason: {error:#}"
        );
    }
}

#[tokio::test]
async fn a_socks4a_proxy_resolves_the_name_so_nothing_is_looked_up_here() {
    assert_left_to_the_proxy("socks4a", Speaks::Socks4, "proxy-resolves-socks4a.test").await;
}

#[tokio::test]
async fn an_http_proxy_resolves_the_name_so_nothing_is_looked_up_here() {
    assert_left_to_the_proxy("http", Speaks::Http, "proxy-resolves-http.test").await;
}

/// A TLS proxy cannot be recorded by a plain listener, so this one asserts
/// the lookup count and that the name was not judged on a local answer.
#[tokio::test]
async fn an_https_proxy_resolves_the_name_so_nothing_is_looked_up_here() {
    let client = client_on(&format!("https://{CLOSED_PORT}"));
    let (lookups, refused) = request(&client, "proxy-resolves-https.test").await;
    assert_eq!(lookups, 0, "a name was looked up on this machine");
    assert!(!refused, "the proxy's name was judged on a local answer");
}

/// Control: `socks5://` leaves the resolving to the client, so the name is
/// looked up here once and judged on that answer.
#[tokio::test]
async fn a_socks5_proxy_leaves_the_name_to_this_machine_which_looks_it_up_once() {
    let client = client_on(&format!("socks5://{CLOSED_PORT}"));
    let (lookups, refused) = request(&client, "client-resolves-socks5.test").await;
    assert_eq!(lookups, 1);
    assert!(refused, "a private answer must be refused");
}

/// Control: a direct connection looks the name up once.
#[tokio::test]
async fn a_direct_connection_looks_the_name_up_once() {
    let client =
        AcceleratedClient::new_guarded(SsrfPolicy::deny_all(), Redirects::Follow, &Route::Direct)
            .unwrap();
    let (lookups, refused) = request(&client, "client-resolves-direct.test").await;
    assert_eq!(lookups, 1);
    assert!(refused, "a private answer must be refused");
}

/// The credential path takes the same decision as the checked loop: no
/// lookup, a credential client is built, and a request on it reaches the proxy.
#[tokio::test]
async fn a_credential_request_through_a_resolving_proxy_looks_nothing_up_here() {
    for (proxy, speaks) in [("socks5h", Speaks::Socks5), ("http", Speaks::Http)] {
        let recorder = Recorder::start(speaks).await;
        let host = format!("credential-{proxy}.test");
        let lookups = ssrf::test_lookup::register(&host, Duration::ZERO, private());
        let client = client_on(&format!("{proxy}://{}", recorder.address));
        let url = Url::parse(&format!("http://{host}/login")).unwrap();
        let prepared = client.credential_client(&url).await;
        assert_eq!(
            lookups.load(Ordering::SeqCst),
            0,
            "{proxy}: a name was looked up on this machine"
        );
        let built = prepared
            .unwrap_or_else(|error| panic!("{proxy}: refused on a local answer: {error:#}"))
            .unwrap_or_else(|| panic!("{proxy}: no credential client was built"));
        let _ = built.post(url.as_str()).body("x").send().await;
        assert!(
            recorder.was_asked_for(&host),
            "{proxy}: the credential request never reached the proxy"
        );
    }
}

/// A session client on the environment route whose proxy variable names
/// `proxy`: it carries every name except `no-proxy.test`.
fn environment_client(proxy: &str) -> AcceleratedClient {
    let mut builder = hyper_util::client::proxy::matcher::Matcher::builder();
    builder = builder.all(proxy).no("no-proxy.test");
    let mut guard = SsrfGuard::new(SsrfPolicy::deny_all(), &Route::Environment);
    guard.names = NameCheck::Environment(Arc::new(builder.build()));
    let entry = crate::session::build_transient_entry(None, None).unwrap();
    AcceleratedClient::from_session_guarded(&entry, guard, None).unwrap()
}

#[tokio::test]
async fn an_environment_http_proxy_carries_names_so_nothing_is_looked_up_here() {
    // The session client holds no real proxy, so only the lookup count and
    // the judgement of the name are asserted here.
    let client = environment_client(&format!("http://{CLOSED_PORT}"));
    let (lookups, refused) = request(&client, "environment-http.test").await;
    assert_eq!(lookups, 0, "a name was looked up on this machine");
    assert!(!refused, "the carried name was judged on a local answer");
    let host = "environment-http-login.test";
    let login = ssrf::test_lookup::register(host, Duration::ZERO, private());
    let url = Url::parse(&format!("http://{host}/login")).unwrap();
    let prepared = client.credential_client(&url).await;
    assert_eq!(login.load(Ordering::SeqCst), 0);
    assert!(prepared.is_ok(), "{prepared:?}");
}

/// Control: a name the environment's proxy does not carry is a direct
/// connection, looked up once and judged.
#[tokio::test]
async fn an_environment_name_no_proxy_carries_is_looked_up_once() {
    let client = environment_client(&format!("http://{CLOSED_PORT}"));
    let (lookups, refused) = request(&client, "no-proxy.test").await;
    assert_eq!(lookups, 1);
    assert!(refused, "a private answer must be refused");
}

/// Control: an environment `socks5://` proxy leaves the name to the client.
#[tokio::test]
async fn an_environment_socks5_proxy_leaves_the_name_to_this_machine() {
    let client = environment_client(&format!("socks5://{CLOSED_PORT}"));
    let (lookups, refused) = request(&client, "environment-socks5.test").await;
    assert_eq!(lookups, 1);
    assert!(refused, "a private answer must be refused");
}

#[tokio::test]
async fn a_credential_request_through_socks5_looks_the_name_up_once() {
    let host = "credential-client-resolves.test";
    let lookups = ssrf::test_lookup::register(host, Duration::ZERO, private());
    let client = client_on(&format!("socks5://{CLOSED_PORT}"));
    let url = Url::parse(&format!("http://{host}/login")).unwrap();
    let prepared = client.credential_client(&url).await;
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
    assert!(prepared.is_err(), "a private answer must be refused");
}
