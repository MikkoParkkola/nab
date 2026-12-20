// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! MIK-6764: putting browser cookies into a session's cookie store.

use cookie_store::{CookieStore, RawCookie, StoreAction};

/// Puts each of `cookies` into `jar` for `url`. Returns how many were stored.
/// If one of them has lapsed by now, the store would expire the cookie it
/// replaces; then the whole batch is undone and nothing is stored.
pub(super) fn put_all(
    jar: &mut CookieStore,
    url: &url::Url,
    cookies: &[&RawCookie<'static>],
) -> usize {
    let before = jar.clone();
    let mut stored = 0;
    for cookie in cookies {
        let Ok(action) = jar.insert_raw(cookie, url) else {
            continue;
        };
        if action == StoreAction::ExpiredExisting {
            *jar = before;
            return 0;
        }
        stored += 1;
    }
    stored
}
