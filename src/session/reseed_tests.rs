// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-6764: refreshing a named session from a browser's cookies.

use cookie_store::RawCookie;
use url::Url;

use super::SessionStore;

impl SessionStore {
    /// Test shorthand: only the stored count of a merge.
    async fn reseed_from_cookies(
        &self,
        name: &str,
        url: &Url,
        cookies: &[RawCookie<'static>],
    ) -> anyhow::Result<usize> {
        let (stored, _refused) = self.reseed_counted(name, url, cookies).await?;
        Ok(stored)
    }
}

fn raw(text: &str) -> RawCookie<'static> {
    RawCookie::parse(text.to_owned()).expect("a cookie")
}

fn url(text: &str) -> Url {
    Url::parse(text).expect("a URL")
}

/// The value the session's jar would send under `name` to `to`, if any.
async fn sent(store: &SessionStore, session: &str, to: &str, name: &str) -> Option<String> {
    let entry = store
        .get_or_create(session, None, None)
        .await
        .expect("the session");
    let jar = entry.jar().lock().expect("the jar");
    jar.matches(&url(to))
        .into_iter()
        .find(|cookie| cookie.name() == name)
        .map(|cookie| cookie.value().to_owned())
}

#[tokio::test]
async fn a_cookie_replaces_its_own_slot_and_keeps_the_others() {
    let store = SessionStore::new();
    let site = "https://site.test/";
    store
        .get_or_create("reseed-keep", Some("sid=old; theme=dark"), Some(site))
        .await
        .expect("the session");
    let stored = store
        .reseed_from_cookies("reseed-keep", &url(site), &[raw("sid=new; Path=/; Secure")])
        .await
        .expect("the merge");
    assert_eq!(stored, 1);
    assert_eq!(
        sent(&store, "reseed-keep", site, "sid").await.as_deref(),
        Some("new")
    );
    assert_eq!(
        sent(&store, "reseed-keep", site, "theme").await.as_deref(),
        Some("dark")
    );
}

#[tokio::test]
async fn a_domain_cookie_stays_a_domain_cookie() {
    let store = SessionStore::new();
    let app = url("https://app.site.test/");
    store
        .reseed_from_cookies(
            "reseed-domain",
            &app,
            &[raw("sid=d; Domain=site.test; Path=/")],
        )
        .await
        .expect("the merge");
    assert_eq!(
        sent(&store, "reseed-domain", "https://other.site.test/", "sid")
            .await
            .as_deref(),
        Some("d")
    );
}

#[tokio::test]
async fn a_host_only_cookie_is_not_sent_to_a_sibling() {
    let store = SessionStore::new();
    let app = url("https://app.site.test/");
    store
        .reseed_from_cookies("reseed-host", &app, &[raw("sid=h; Path=/")])
        .await
        .expect("the merge");
    assert_eq!(
        sent(&store, "reseed-host", "https://app.site.test/", "sid")
            .await
            .as_deref(),
        Some("h")
    );
    assert_eq!(
        sent(&store, "reseed-host", "https://other.site.test/", "sid").await,
        None
    );
}

#[tokio::test]
async fn the_cookies_the_store_refused_are_counted() {
    let store = SessionStore::new();
    let counts = store
        .reseed_counted(
            "reseed-counted",
            &url("https://site.test/"),
            &[
                raw("sid=x; Path=/"),
                raw("sid2=y; Domain=other.test; Path=/"),
            ],
        )
        .await
        .expect("the merge");
    assert_eq!(counts, (1, 1));
}

#[tokio::test]
async fn a_cookie_of_another_site_is_refused() {
    let store = SessionStore::new();
    let stored = store
        .reseed_from_cookies(
            "reseed-foreign",
            &url("https://site.test/"),
            &[raw("sid=x; Domain=other.test; Path=/")],
        )
        .await
        .expect("the merge");
    assert_eq!(stored, 0);
    assert_eq!(
        sent(&store, "reseed-foreign", "https://other.test/", "sid").await,
        None
    );
}

#[tokio::test]
async fn a_new_name_is_added_and_a_missing_session_is_created() {
    let store = SessionStore::new();
    assert!(!store.contains("reseed-new").await);
    let stored = store
        .reseed_from_cookies(
            "reseed-new",
            &url("https://site.test/"),
            &[raw("token=t; Path=/")],
        )
        .await
        .expect("the merge");
    assert_eq!(stored, 1);
    assert!(store.contains("reseed-new").await);
}

#[tokio::test]
async fn a_host_only_and_a_domain_cookie_share_one_slot() {
    let store = SessionStore::new();
    let site = url("https://site.test/");
    store
        .reseed_from_cookies(
            "reseed-slot",
            &site,
            &[
                raw("sid=first; Path=/"),
                raw("sid=second; Domain=site.test; Path=/"),
            ],
        )
        .await
        .expect("the merge");
    assert_eq!(
        sent(&store, "reseed-slot", "https://site.test/", "sid")
            .await
            .as_deref(),
        Some("second")
    );
    let entry = store
        .get_or_create("reseed-slot", None, None)
        .await
        .expect("the session");
    let jar = entry.jar().lock().expect("the jar");
    let copies = jar
        .iter_any()
        .filter(|cookie| cookie.name() == "sid")
        .count();
    assert_eq!(copies, 1, "one slot holds one cookie");
}

#[tokio::test]
async fn an_empty_batch_creates_no_session() {
    let store = SessionStore::new();
    let stored = store
        .reseed_from_cookies("reseed-empty", &url("https://site.test/"), &[])
        .await
        .expect("the merge");
    assert_eq!(stored, 0);
    assert!(!store.contains("reseed-empty").await);
}

#[tokio::test]
async fn an_unaccepted_browser_is_an_error_that_creates_no_session() {
    let store = SessionStore::new();
    for browser in ["crome", "edge", ""] {
        let error = store
            .reseed("reseed-typo", "https://site.test/", browser)
            .await
            .expect_err("the browser is not accepted");
        assert!(error.to_string().contains("brave"), "{browser:?}: {error}");
    }
    assert!(!store.contains("reseed-typo").await);
    assert!(
        store
            .reseed("reseed-typo", "not a url", "brave")
            .await
            .is_err()
    );
}

/// What a refresh stores is what a saved and reloaded session holds (where
/// sessions are saved at all), written through the real persistence code to a
/// temporary directory.
#[cfg(not(windows))]
#[tokio::test]
async fn a_refreshed_cookie_survives_a_save_and_a_reload() {
    let store = SessionStore::new();
    let site = url("https://site.test/");
    store
        .reseed_from_cookies("reseed-disk", &site, &[raw("sid=kept; Path=/; Secure")])
        .await
        .expect("the merge");
    let entry = store
        .get_or_create("reseed-disk", None, None)
        .await
        .expect("the session");
    let dir = tempfile::tempdir().expect("a temporary directory");
    let reloaded = super::reloaded_for_test("reseed-disk", &entry, dir.path());
    let jar = reloaded.jar().lock().expect("the jar");
    let value = jar
        .matches(&site)
        .into_iter()
        .find(|cookie| cookie.name() == "sid")
        .map(|cookie| cookie.value().to_owned());
    assert_eq!(value.as_deref(), Some("kept"));
}

/// A cookie that lapses while the batch goes in undoes the whole batch, and
/// the caller is told so.
#[test]
fn a_cookie_that_lapses_during_the_merge_undoes_the_batch_and_says_so() {
    let site = url("https://site.test/");
    let mut jar = cookie_store::CookieStore::default();
    jar.insert_raw(&raw("sid=live; Path=/; Secure"), &site)
        .expect("the live cookie");
    let mut gone = raw("sid=gone; Path=/; Secure");
    gone.set_expires(time::OffsetDateTime::now_utc() - time::Duration::seconds(5));
    let fresh = raw("other=1; Path=/; Secure");
    let outcome = super::reseed_put::put_all(&mut jar, &site, &[&fresh, &gone]);
    // Undone is its own answer, not a count of nothing (printed so the test
    // reads the same before and after the answer changed type).
    assert_eq!(format!("{outcome:?}"), "None");
    assert!(jar.get("site.test", "/", "other").is_none());
    assert_eq!(
        jar.get("site.test", "/", "sid")
            .map(|held| held.value().to_owned())
            .as_deref(),
        Some("live")
    );
}

/// A cookie that is about to lapse is not stored, so it can never expire the
/// live cookie it would replace.
#[tokio::test]
async fn a_cookie_that_is_about_to_lapse_leaves_the_stored_one_alone() {
    let store = SessionStore::new();
    let site = url("https://site.test/");
    store
        .get_or_create("reseed-lapse", Some("sid=live"), Some(site.as_str()))
        .await
        .expect("the session");
    let mut lapsing = raw("sid=gone; Path=/; Secure");
    lapsing.set_expires(time::OffsetDateTime::now_utc() + time::Duration::seconds(1));
    let stored = store
        .reseed_from_cookies("reseed-lapse", &site, &[lapsing])
        .await
        .expect("the merge");
    assert_eq!(stored, 0);
    assert_eq!(
        sent(&store, "reseed-lapse", site.as_str(), "sid")
            .await
            .as_deref(),
        Some("live")
    );
}
