//! MIK-11536: the session jar refuses a cookie whose `Domain` is a public suffix.

use std::sync::Arc;

use cookie_store::{CookieStore as PersistentCookieStore, RawCookie};
use reqwest::cookie::CookieStore as _;
use reqwest::header::HeaderValue;
use url::Url;

use super::{SessionJar, SessionStore, SuffixGuarded};

fn url(text: &str) -> Url {
    Url::parse(text).expect("a URL")
}

/// A jar and the provider a session's client writes through.
fn guarded() -> (Arc<SessionJar>, SuffixGuarded) {
    let jar = Arc::new(SessionJar::new(PersistentCookieStore::default()));
    (Arc::clone(&jar), SuffixGuarded(jar))
}

fn set(guard: &SuffixGuarded, from: &str, header: &'static str) {
    let value = HeaderValue::from_static(header);
    guard.set_cookies(&mut std::iter::once(&value), &url(from));
}

/// Whether the jar sends a cookie named `sid` to `to`.
fn sends_sid(jar: &SessionJar, to: &str) -> bool {
    jar.cookies(&url(to))
        .and_then(|value| value.to_str().ok().map(str::to_owned))
        .is_some_and(|text| text.contains("sid="))
}

#[test]
fn a_set_cookie_for_an_icann_public_suffix_is_refused() {
    let (jar, guard) = guarded();
    set(
        &guard,
        "https://shop.example.co.uk/",
        "sid=1; Domain=co.uk; Path=/",
    );
    assert!(!sends_sid(&jar, "https://shop.example.co.uk/"));
    assert!(!sends_sid(&jar, "https://other.co.uk/"));
}

#[test]
fn a_set_cookie_for_a_private_public_suffix_is_refused() {
    let (jar, guard) = guarded();
    set(
        &guard,
        "https://alice.github.io/",
        "sid=1; Domain=github.io; Path=/",
    );
    assert!(!sends_sid(&jar, "https://alice.github.io/"));
    assert!(!sends_sid(&jar, "https://bob.github.io/"));
}

#[test]
fn a_registrable_domain_and_a_host_only_cookie_are_kept() {
    let (jar, guard) = guarded();
    set(
        &guard,
        "https://shop.example.co.uk/",
        "sid=1; Domain=example.co.uk; Path=/",
    );
    assert!(sends_sid(&jar, "https://www.example.co.uk/"));
    let (jar, guard) = guarded();
    set(&guard, "https://shop.example.co.uk/", "sid=1; Path=/");
    assert!(sends_sid(&jar, "https://shop.example.co.uk/"));
    assert!(!sends_sid(&jar, "https://www.example.co.uk/"));
}

#[tokio::test]
async fn a_refreshed_session_refuses_a_public_suffix_domain() {
    let store = SessionStore::new();
    let site = url("https://shop.example.co.uk/");
    let cookies = [
        RawCookie::parse("sid=1; Domain=co.uk; Path=/".to_owned()).expect("a cookie"),
        RawCookie::parse("keep=1; Domain=example.co.uk; Path=/".to_owned()).expect("a cookie"),
    ];
    let counts = store
        .reseed_counted("suffix-reseed", &site, &cookies)
        .await
        .expect("the merge");
    assert_eq!(
        counts,
        (1, 1),
        "the suffix cookie is refused, the other kept"
    );
    let entry = store
        .get_or_create("suffix-reseed", None, None)
        .await
        .expect("the session");
    assert!(!sends_sid(entry.jar(), "https://shop.example.co.uk/"));
}

fn set_bytes(guard: &SuffixGuarded, from: &str, header: &[u8]) {
    let value = HeaderValue::from_bytes(header).expect("a header value");
    guard.set_cookies(&mut std::iter::once(&value), &url(from));
}

#[test]
fn a_non_ascii_public_suffix_domain_is_refused_in_both_spellings() {
    // `рф` is the Russian country suffix; `xn--p1ai` is its A-label.
    let site = "https://shop.example.xn--p1ai/";
    let (jar, guard) = guarded();
    set_bytes(&guard, site, "sid=1; Domain=рф; Path=/".as_bytes());
    assert!(!sends_sid(&jar, site), "the U-label suffix was stored");
    assert!(!sends_sid(&jar, "https://other.xn--p1ai/"));
    let (jar, guard) = guarded();
    set(&guard, site, "sid=1; Domain=xn--p1ai; Path=/");
    assert!(!sends_sid(&jar, site), "the A-label suffix was stored");
    // The control: a registrable domain under that suffix, in either spelling.
    let (jar, guard) = guarded();
    set_bytes(&guard, site, "sid=1; Domain=example.рф; Path=/".as_bytes());
    assert!(sends_sid(&jar, "https://www.example.xn--p1ai/"));
}

#[test]
fn a_domain_that_cannot_be_read_is_refused_not_kept() {
    let site = "https://shop.example.co.uk/";
    // Bytes that are not UTF-8, and a Domain with a character no name has.
    let (jar, guard) = guarded();
    set_bytes(&guard, site, b"sid=1; Domain=co\xff.uk; Path=/");
    assert!(!sends_sid(&jar, site));
    let (jar, guard) = guarded();
    set(&guard, site, "sid=1; Domain=exa mple.co.uk; Path=/");
    assert!(!sends_sid(&jar, site));
}

#[test]
fn a_header_that_is_not_utf8_is_dropped_by_the_store_itself_so_nothing_is_lost() {
    // reqwest_cookie_store 0.10.0 (src/lib.rs:102-108) keeps only headers that
    // are valid UTF-8, with or without a Domain: refusing one at the guard
    // loses no cookie the store would have kept.
    let site = "https://shop.example.co.uk/";
    let header = b"sid=caf\xe9; Path=/";
    let bare = SessionJar::new(PersistentCookieStore::default());
    let value = HeaderValue::from_bytes(header).expect("a header value");
    bare.set_cookies(&mut std::iter::once(&value), &url(site));
    assert!(!sends_sid(&bare, site), "the store kept it");
    let (jar, guard) = guarded();
    set_bytes(&guard, site, header);
    assert!(!sends_sid(&jar, site));
}

#[test]
fn the_suffix_test_reads_case_dots_and_names_the_list_lacks() {
    for domain in [
        "co.uk",
        "CO.UK",
        ".co.uk",
        "github.io",
        "com",
        "co.uk.",
        "рф",
        "xn--p1ai",
        // A name that cannot be canonicalised is refused, not kept.
        "",
        "exa mple.co.uk",
    ] {
        assert!(
            super::is_public_suffix_domain(domain),
            "not refused: {domain}"
        );
    }
    for domain in [
        "example.co.uk",
        ".example.co.uk",
        "alice.github.io",
        "example.рф",
        "localhost",
        "intranet",
        "127.0.0.1",
    ] {
        assert!(
            !super::is_public_suffix_domain(domain),
            "wrongly refused: {domain}"
        );
    }
}

#[tokio::test]
async fn a_session_client_drops_a_suffix_domain_a_server_sets() {
    // Proves the guard is wired into the client the session builds: a real
    // answer from a local server, reached under a name that sits below co.uk.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let addr = listener.local_addr().expect("an address");
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut head = [0u8; 2048];
        let _ = socket.read(&mut head).await;
        let reply = "HTTP/1.1 200 OK\r\n\
                     Set-Cookie: sid=1; Domain=co.uk; Path=/\r\n\
                     Set-Cookie: ok=1; Domain=example.co.uk; Path=/\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = socket.write_all(reply.as_bytes()).await;
    });
    let jar = Arc::new(SessionJar::new(PersistentCookieStore::default()));
    let client = super::session_client_builder(&super::random_profile(), Arc::clone(&jar))
        .no_proxy()
        .resolve("shop.example.co.uk", addr)
        .build()
        .expect("the client");
    client
        .get(format!("http://shop.example.co.uk:{}/", addr.port()))
        .send()
        .await
        .expect("the answer");
    let sent = jar
        .cookies(&url("http://shop.example.co.uk/"))
        .and_then(|value| value.to_str().ok().map(str::to_owned))
        .unwrap_or_default();
    assert!(
        sent.contains("ok=1"),
        "the registrable domain is kept: {sent}"
    );
    assert!(
        !sent.contains("sid="),
        "the suffix domain was stored: {sent}"
    );
}

#[cfg(not(windows))]
#[tokio::test]
async fn a_session_file_with_a_suffix_cookie_loads_unchanged() {
    let store = SessionStore::new();
    let site = url("https://shop.example.co.uk/");
    let entry = store
        .get_or_create("suffix-file", None, None)
        .await
        .expect("the session");
    // Written straight into the store, as an older nab would have kept it.
    let old = RawCookie::parse("sid=1; Domain=co.uk; Path=/".to_owned()).expect("a cookie");
    entry
        .jar()
        .lock()
        .expect("the jar")
        .insert_raw(&old, &site)
        .expect("the store takes it");
    let dir = tempfile::tempdir().expect("a temporary directory");
    let reloaded = super::reloaded_for_test("suffix-file", &entry, dir.path());
    assert!(sends_sid(reloaded.jar(), "https://shop.example.co.uk/"));
}
