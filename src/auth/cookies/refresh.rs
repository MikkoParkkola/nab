// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-6764: the browser's cookies for one URL as raw cookies with their own
//! scope, for refreshing a named session (`SessionStore::reseed`).

use std::collections::HashMap;

use anyhow::{Result, bail};
use cookie_store::RawCookie;
use url::Url;

use super::{CookieSource, ScopedCookie, configured_keychain_interaction, python_route, scope};

/// A row that expires within this many microseconds is not imported: the cookie
/// store would treat one that lapses in between as the expiry of the stored
/// cookie it replaces.
const EXPIRY_MARGIN_MICROS: i64 = 5_000_000;

/// How a failed read of a browser's cookies is reported: as no cookies (what
/// every request path has always done) or as an error (a refresh must not mix
/// "the read failed" with "the browser has none").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadFailure {
    AsEmpty,
    AsError,
}

/// The cookie source a refresh may read: brave, chrome, firefox or safari.
/// Any other name (a typo, or edge, which has no source of its own) is an
/// error, never a silent fall back to another browser.
pub(crate) fn accepted_refresh_browser(name: &str) -> Result<CookieSource> {
    match name.trim().to_lowercase().as_str() {
        "brave" => Ok(CookieSource::Brave),
        "chrome" => Ok(CookieSource::Chrome),
        "firefox" => Ok(CookieSource::Firefox),
        "safari" => Ok(CookieSource::Safari),
        _ => bail!(
            "cookies of {name:?} cannot refresh a session: use brave, chrome, firefox or safari \
             (edge cookies cannot be read yet)"
        ),
    }
}

/// The raw cookies a browser would send to `url` at `now` (a Chromium
/// `expires_utc` value), each with its own domain kind, path, `Secure`,
/// `HttpOnly` and expiry. A row that is about to expire, or that cannot be
/// written as a cookie, is left out.
///
/// # Errors
/// Two rows of one host, path and name that differ only in being host-only or
/// shared with subdomains: the cookie store keeps one cookie per slot, so the
/// batch stops, naming the cookie but not its value.
pub(super) fn refresh_cookies(
    cookies: &[ScopedCookie],
    url: &Url,
    now: i64,
) -> Result<Vec<RawCookie<'static>>> {
    let mut kinds: HashMap<(String, String, String), bool> = HashMap::new();
    let mut out = Vec::new();
    for cookie in scope::eligible(cookies, url, now) {
        if cookie.expires_utc != 0 && cookie.expires_utc - now < EXPIRY_MARGIN_MICROS {
            continue;
        }
        let shared = cookie.host_key.starts_with('.');
        let host = cookie.host_key.trim_start_matches('.').to_owned();
        let path = scope::normalized_path(&cookie.path).to_owned();
        let slot = (host.clone(), path.clone(), cookie.name.clone());
        if let Some(&seen) = kinds.get(&slot)
            && seen != shared
        {
            bail!(
                "the browser holds two cookies named {} for {host}{path}, one for the host \
                 alone and one shared with its subdomains; refresh is not possible",
                cookie.name
            );
        }
        kinds.insert(slot, shared);
        let mut raw = RawCookie::new(cookie.name.clone(), cookie.value.clone());
        raw.set_path(path);
        raw.set_secure(cookie.is_secure.then_some(true));
        raw.set_http_only(cookie.is_httponly.then_some(true));
        set_same_site(&mut raw, cookie.samesite);
        if shared {
            raw.set_domain(host);
        }
        if let Some(at) = lapse_time(cookie.expires_utc) {
            raw.set_expires(at);
        }
        out.push(raw);
    }
    Ok(out)
}

/// Gives `raw` the browser's `SameSite` value: Chromium's 0 is None, 1 Lax, 2
/// Strict; -1 (unspecified) and anything else leaves the attribute unset, as
/// the browser holds it. `cookie_store` does not re-export the `SameSite` type,
/// so the value is read off a parsed attribute instead of adding a dependency.
fn set_same_site(raw: &mut RawCookie<'static>, chromium: i64) {
    let word = match chromium {
        0 => "None",
        1 => "Lax",
        2 => "Strict",
        _ => return,
    };
    if let Ok(probe) = RawCookie::parse(format!("p=1; SameSite={word}")) {
        raw.set_same_site(probe.same_site());
    }
}

/// The moment a row lapses, as a date: none for a session cookie. The
/// browser's own absolute time, not "now plus what was left when read".
fn lapse_time(expires_utc: i64) -> Option<time::OffsetDateTime> {
    (expires_utc != 0)
        .then_some((expires_utc - scope::UNIX_EPOCH_IN_CHROMIUM_MICROS) / 1_000_000)
        .and_then(|unix| time::OffsetDateTime::from_unix_timestamp(unix).ok())
}

/// Whether the reader printed its own error object in place of a list.
fn is_reader_error(stdout: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(stdout)
        .is_ok_and(|value| value.get("__error__").is_some())
}

/// What the Python reader's run gives: its cookies, or per `failure` nothing
/// or an error when it did not succeed (a non-zero exit, or the reader's own
/// error object).
pub(super) fn python_output(
    success: bool,
    stdout: &str,
    failure: ReadFailure,
) -> Result<Vec<ScopedCookie>> {
    if !success || is_reader_error(stdout) {
        return match failure {
            ReadFailure::AsEmpty => Ok(Vec::new()),
            ReadFailure::AsError => bail!("the Python cookie reader failed"),
        };
    }
    Ok(python_route::parse_records(stdout)
        .into_iter()
        .zip(0_i64..)
        .filter_map(|(record, order)| record.into_scoped(order))
        .collect())
}

impl CookieSource {
    /// The cookies of this source a browser would send to `url`, as raw
    /// cookies for [`crate::session::SessionStore::reseed`].
    ///
    /// # Errors
    /// A failed read (per `failure`) and the errors of [`refresh_cookies`].
    pub(crate) fn refresh_cookies_for_url(
        self,
        url: &Url,
        failure: ReadFailure,
    ) -> Result<Vec<RawCookie<'static>>> {
        let cookies = self.scoped_cookies(url, configured_keychain_interaction(), failure)?;
        refresh_cookies(&cookies, url, scope::now_utc())
    }
}
