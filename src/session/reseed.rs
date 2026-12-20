// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! MIK-6764: refresh an existing named session from a browser's own cookies.

use anyhow::{Context, Result};
use cookie_store::{RawCookie, StoreAction};

use super::{SessionStore, validate_session_name};
use crate::auth::cookies::{ReadFailure, accepted_refresh_browser};

impl SessionStore {
    /// Adds the cookies `browser` holds for `url` to the session `name`,
    /// creating the session when it does not exist: a cookie of the same
    /// host, path and name replaces the stored one, any other is added, and a
    /// cookie that does not belong to `url`'s site is refused by the cookie
    /// store. Returns how many cookies were stored; `0` means the browser had
    /// none for the site (the session is then left as it was, and not created).
    ///
    /// `browser` is brave, chrome, firefox or safari; any other name, and a
    /// browser read that fails, is an error and changes nothing.
    ///
    /// The caller saves the session ([`SessionStore::persist`]).
    ///
    /// # Errors
    ///
    /// An invalid session name or URL, an unaccepted browser name, a failed
    /// read of the browser's cookies, or two browser cookies that share one
    /// slot of the cookie store.
    #[doc(hidden)]
    pub async fn reseed(&self, name: &str, url: &str, browser: &str) -> Result<usize> {
        validate_session_name(name)?;
        let source = accepted_refresh_browser(browser)?;
        let url: url::Url = url.parse().context("invalid URL")?;
        let read_url = url.clone();
        let cookies = tokio::task::spawn_blocking(move || {
            source.refresh_cookies_for_url(&read_url, ReadFailure::AsError)
        })
        .await
        .context("the browser read did not finish")??;
        self.reseed_from_cookies(name, &url, &cookies).await
    }

    /// The merge of [`Self::reseed`] for cookies already read. The session is
    /// created only when there is something to store. All cookies go in under
    /// one lock of the session's cookie store, which is released before the
    /// caller saves the session.
    pub(crate) async fn reseed_from_cookies(
        &self,
        name: &str,
        url: &url::Url,
        cookies: &[RawCookie<'static>],
    ) -> Result<usize> {
        if cookies.is_empty() {
            return Ok(0);
        }
        let entry = self.get_or_create(name, None, Some(url.as_str())).await?;
        let mut jar = entry
            .jar()
            .lock()
            .map_err(|_| anyhow::anyhow!("session cookie store lock poisoned"))?;
        let soon = time::OffsetDateTime::now_utc() + time::Duration::seconds(2);
        Ok(cookies
            .iter()
            // Looked at again here: a row that lapsed while this call waited
            // for the session would be taken for an expiry of the stored one.
            .filter(|cookie| cookie.expires_datetime().is_none_or(|at| at > soon))
            .filter(|cookie| {
                matches!(
                    jar.insert_raw(cookie, url),
                    Ok(StoreAction::Inserted | StoreAction::UpdatedExisting)
                )
            })
            .count())
    }
}
