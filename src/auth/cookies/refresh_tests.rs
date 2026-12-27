// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-6764: refresh cookies keep their own scope.

use cookie_store::RawCookie;
use url::Url;

use super::refresh::{ReadFailure, accepted_refresh_browser, python_output, refresh_cookies};
use super::scope::{ScopedCookie, now_utc};

const HOUR_MICROS: i64 = 3_600 * 1_000_000;

fn row(name: &str, value: &str, host_key: &str, path: &str) -> ScopedCookie {
    ScopedCookie {
        samesite: -1,
        is_httponly: false,
        creation_utc: 1,
        is_secure: false,
        expires_utc: 0,
        path: path.to_owned(),
        host_key: host_key.to_owned(),
        value: value.to_owned(),
        name: name.to_owned(),
    }
}

fn url(text: &str) -> Url {
    Url::parse(text).expect("a URL")
}

fn named<'a>(cookies: &'a [RawCookie<'static>], name: &str) -> &'a RawCookie<'static> {
    cookies
        .iter()
        .find(|cookie| cookie.name() == name)
        .unwrap_or_else(|| panic!("no cookie named {name}"))
}

fn names<'a>(cookies: &'a [RawCookie<'static>]) -> Vec<&'a str> {
    cookies.iter().map(RawCookie::name).collect()
}

#[test]
fn a_row_keeps_its_domain_kind_path_flags_and_expiry() {
    let mut domain = row("sid", "a", ".site.test", "/app");
    domain.is_secure = true;
    domain.is_httponly = true;
    domain.expires_utc = now_utc() + HOUR_MICROS;
    let host_only = row("pref", "b", "app.site.test", "/");
    let cookies = refresh_cookies(
        &[domain, host_only],
        &url("https://app.site.test/app/x"),
        now_utc(),
    )
    .expect("the rows convert");
    let sid = named(&cookies, "sid");
    assert_eq!(sid.domain(), Some("site.test"));
    assert_eq!(sid.path(), Some("/app"));
    assert_eq!(sid.secure(), Some(true));
    assert_eq!(sid.http_only(), Some(true));
    assert!(sid.expires_datetime().is_some(), "a persistent cookie");
    let pref = named(&cookies, "pref");
    assert_eq!(pref.domain(), None);
    assert_eq!(pref.path(), Some("/"));
    assert!(pref.expires_datetime().is_none(), "a session cookie");
}

#[test]
fn only_the_rows_for_the_url_are_converted() {
    let mut secure = row("secure", "1", "site.test", "/");
    secure.is_secure = true;
    let rows = [
        row("here", "1", "site.test", "/"),
        row("elsewhere", "1", "site.test", "/other"),
        secure,
        row("foreign", "1", "other.test", "/"),
    ];
    let cookies =
        refresh_cookies(&rows, &url("http://site.test/x"), now_utc()).expect("the rows convert");
    assert_eq!(names(&cookies), ["here"]);
}

#[test]
fn an_expired_or_nearly_expired_row_is_skipped() {
    let now = now_utc();
    let mut expired = row("expired", "1", "site.test", "/");
    expired.expires_utc = now - 1_000_000;
    let mut soon = row("soon", "1", "site.test", "/");
    soon.expires_utc = now + 2_000_000;
    let mut later = row("later", "1", "site.test", "/");
    later.expires_utc = now + HOUR_MICROS;
    let cookies = refresh_cookies(&[expired, soon, later], &url("https://site.test/"), now)
        .expect("the rows convert");
    assert_eq!(names(&cookies), ["later"]);
}

#[test]
fn two_rows_in_one_slot_stop_the_refresh_without_showing_a_value() {
    let rows = [
        row("sid", "SECRET-ONE", ".site.test", "/"),
        row("sid", "SECRET-TWO", "site.test", "/"),
    ];
    let error = refresh_cookies(&rows, &url("https://site.test/"), now_utc())
        .expect_err("two kinds in one slot");
    let text = format!("{error:#}");
    assert!(text.contains("sid"), "the name is missing: {text}");
    assert!(!text.contains("SECRET"), "a value is shown: {text}");
}

#[test]
fn each_samesite_value_of_a_row_reaches_the_cookie_and_the_jar() {
    let site = url("https://app.site.test/");
    for (value, word) in [(0, "None"), (1, "Lax"), (2, "Strict")] {
        let mut stored_row = row("sid", "a", "app.site.test", "/");
        stored_row.is_secure = true;
        stored_row.samesite = value;
        let cookies = refresh_cookies(&[stored_row], &site, now_utc()).expect("the row converts");
        let expected = RawCookie::parse(format!("p=1; SameSite={word}"))
            .expect("a cookie")
            .same_site();
        assert!(expected.is_some(), "{word} parses");
        assert_eq!(
            cookies[0].same_site(),
            expected,
            "the cookie, value {value}"
        );
        let mut jar = cookie_store::CookieStore::default();
        jar.insert_raw(&cookies[0], &site)
            .expect("the store takes it");
        let held = jar.get("app.site.test", "/", "sid").expect("it is stored");
        assert_eq!(held.same_site(), expected, "the jar, value {value}");
    }
    let unspecified = refresh_cookies(&[row("sid", "a", "app.site.test", "/")], &site, now_utc())
        .expect("the row converts");
    assert_eq!(unspecified[0].same_site(), None, "-1 stays unset");
}

#[test]
fn only_four_browsers_are_accepted_for_a_refresh() {
    for accepted in ["brave", "Chrome", "FIREFOX", " safari "] {
        assert!(accepted_refresh_browser(accepted).is_ok(), "{accepted}");
    }
    for refused in ["edge", "crome", "", "opera"] {
        let Err(error) = accepted_refresh_browser(refused) else {
            panic!("{refused:?} was accepted");
        };
        let text = error.to_string();
        for name in ["brave", "chrome", "firefox", "safari"] {
            assert!(text.contains(name), "{refused:?}: {name} not named: {text}");
        }
    }
}

#[test]
fn a_failed_python_read_is_empty_for_requests_and_an_error_for_a_refresh() {
    let empty = python_output(false, "", ReadFailure::AsEmpty).expect("empty, as always");
    assert!(empty.is_empty(), "{} cookies", empty.len());
    assert!(python_output(false, "", ReadFailure::AsError).is_err());
    assert!(python_output(true, "", ReadFailure::AsError).is_ok());
}

/// The reader reports its own failure (no module, no browser) as an object
/// with an `__error__` key and a zero exit: still a failed read.
#[test]
fn a_python_error_object_is_an_error_for_a_refresh_and_empty_for_requests() {
    let reply = r#"{"__error__":"no module"}"#;
    assert!(python_output(true, reply, ReadFailure::AsError).is_err());
    let empty = python_output(true, reply, ReadFailure::AsEmpty).expect("empty, as always");
    assert!(empty.is_empty(), "{} cookies", empty.len());
}
