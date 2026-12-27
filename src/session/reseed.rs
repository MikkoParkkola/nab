// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-6764: refresh an existing named session from a browser's own cookies.

use anyhow::{Context, Result};
use cookie_store::RawCookie;

use super::{SessionStore, validate_session_name};
use crate::auth::cookies::{ReadFailure, accepted_refresh_browser};

impl SessionStore {
    /// Adds the cookies `browser` holds for `url` to the session `name`,
    /// creating the session when it does not exist: a cookie of the same
    /// host, path and name replaces the stored one, any other is added, and a
    /// cookie that does not belong to `url`'s site is refused by the cookie
    /// store. The result is `(stored, refused)`; `(0, 0)` says the browser held
    /// nothing for the site and the session is untouched and not created. When
    /// the store refuses everything, `(0, n)` comes back and an empty session
    /// may now exist.
    ///
    /// `browser` is brave, chrome, firefox or safari; any other name, and a
    /// browser read that fails, is an error and changes nothing.
    ///
    /// The caller saves the session ([`SessionStore::persist`]).
    ///
    /// # Errors
    ///
    /// An invalid session name or URL, an unaccepted browser name, a failed
    /// read of the browser's cookies, a cookie that lapsed while the batch
    /// went in (the batch is undone), or two browser cookies that share one
    /// slot of the cookie store.
    #[doc(hidden)]
    pub async fn reseed(&self, name: &str, url: &str, browser: &str) -> Result<(usize, usize)> {
        validate_session_name(name)?;
        let source = accepted_refresh_browser(browser)?;
        let url: url::Url = url.parse().context("invalid URL")?;
        let read_url = url.clone();
        let cookies = tokio::task::spawn_blocking(move || {
            source.refresh_cookies_for_url(&read_url, ReadFailure::AsError)
        })
        .await
        .context("the browser read did not finish")??;
        self.reseed_counted(name, &url, &cookies).await
    }

    /// The merge of [`Self::reseed`] for cookies already read: how many were
    /// stored and how many the store refused. The session is
    /// created only when there is something to store. All cookies go in under
    /// one lock of the session's cookie store, which is released before the
    /// caller saves the session.
    pub(crate) async fn reseed_counted(
        &self,
        name: &str,
        url: &url::Url,
        cookies: &[RawCookie<'static>],
    ) -> Result<(usize, usize)> {
        let soon = time::OffsetDateTime::now_utc() + time::Duration::seconds(2);
        let live: Vec<&RawCookie<'static>> = cookies
            .iter()
            .filter(|cookie| cookie.expires_datetime().is_none_or(|at| at > soon))
            .collect();
        if live.is_empty() {
            return Ok((0, 0));
        }
        let entry = self.get_or_create(name, None, Some(url.as_str())).await?;
        let mut jar = entry
            .jar()
            .lock()
            .map_err(|_| anyhow::anyhow!("session cookie store lock poisoned"))?;
        super::reseed_put::put_all(&mut jar, url, &live).ok_or_else(|| {
            anyhow::anyhow!(
                "a cookie lapsed while the refresh ran, so it was undone and nothing changed; \
                 try again"
            )
        })
    }
}
