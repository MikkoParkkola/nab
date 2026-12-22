// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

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

#[test]
fn the_suffix_test_reads_case_dots_and_names_the_list_lacks() {
    for domain in ["co.uk", "CO.UK", ".co.uk", "github.io", "com", "co.uk."] {
        assert!(super::is_public_suffix_domain(domain), "kept: {domain}");
    }
    for domain in [
        "example.co.uk",
        ".example.co.uk",
        "alice.github.io",
        "localhost",
        "intranet",
        "127.0.0.1",
        "",
    ] {
        assert!(!super::is_public_suffix_domain(domain), "refused: {domain}");
    }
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
