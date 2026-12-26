// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-6764: putting browser cookies into a session's cookie store.

use cookie_store::{CookieStore, RawCookie, StoreAction};

/// Puts each of `cookies` into `jar` for `url`. Returns how many were stored
/// and how many the store refused (a cookie of another site, say), or `None`
/// when one of them had lapsed by now: the store would then expire the cookie
/// it replaces, so the whole batch is undone and nothing is stored.
pub(super) fn put_all(
    jar: &mut CookieStore,
    url: &url::Url,
    cookies: &[&RawCookie<'static>],
) -> Option<(usize, usize)> {
    let before = jar.clone();
    let (mut stored, mut refused) = (0, 0);
    for cookie in cookies {
        // The jar keeps no public-suffix list, so the check is made here.
        if cookie.domain().is_some_and(super::is_public_suffix_domain) {
            refused += 1;
            continue;
        }
        let Ok(action) = jar.insert_raw(cookie, url) else {
            refused += 1;
            continue;
        };
        if action == StoreAction::ExpiredExisting {
            *jar = before;
            return None;
        }
        stored += 1;
    }
    Some((stored, refused))
}
