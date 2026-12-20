// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! MIK-6764: the browser's cookies for one URL as raw cookies with their own
//! scope, for refreshing a named session (`SessionStore::reseed`).
//!
//! RED proof state: every function here is a stub that does nothing useful.

use anyhow::Result;
use cookie_store::RawCookie;
use url::Url;

use super::{CookieSource, ScopedCookie};

/// How a failed read of a browser's cookies is reported: as no cookies (what
/// every request path has always done) or as an error (a refresh must not mix
/// "the read failed" with "the browser has none").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // RED proof state: AsEmpty is first used by the real python_cookies.
pub(crate) enum ReadFailure {
    AsEmpty,
    AsError,
}

/// The cookie source a refresh may read: brave, chrome, firefox or safari.
/// Any other name (a typo, or edge, which has no source of its own) is an
/// error, never a silent fall back to another browser.
pub(crate) fn accepted_refresh_browser(name: &str) -> Result<CookieSource> {
    Ok(CookieSource::from_browser_name(name))
}

/// The raw cookies a browser would send to `url` at `now` (a Chromium
/// `expires_utc` value), each with its own domain kind, path, `Secure`,
/// `HttpOnly` and expiry.
pub(super) fn refresh_cookies(
    _cookies: &[ScopedCookie],
    _url: &Url,
    _now: i64,
) -> Result<Vec<RawCookie<'static>>> {
    Ok(Vec::new())
}

/// What the Python reader's run gives: its cookies, or per `failure` nothing
/// or an error when it did not succeed.
#[allow(dead_code)] // RED proof state: the real python_cookies calls it.
pub(super) fn python_output(
    _success: bool,
    _stdout: &str,
    _failure: ReadFailure,
) -> Result<Vec<ScopedCookie>> {
    Ok(Vec::new())
}

impl CookieSource {
    /// The cookies of this source a browser would send to `url`, as raw
    /// cookies for [`crate::session::SessionStore::reseed`].
    pub(crate) fn refresh_cookies_for_url(
        self,
        url: &Url,
        failure: ReadFailure,
    ) -> Result<Vec<RawCookie<'static>>> {
        let _ = (url, failure);
        refresh_cookies(&[], url, 0)
    }
}
