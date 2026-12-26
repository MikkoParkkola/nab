// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Shared HTTP client and session-store singletons for `nab-mcp` tools.
//!
//! Both `OnceCell` globals are initialised lazily on first use and live for the
//! process lifetime, so all tool invocations share the same connection pool.
//! Named sessions additionally persist their cookie jars to encrypted files
//! under `~/.nab/sessions/` on non-Windows platforms.

use std::fmt::Write as _;

use rust_mcp_sdk::schema::schema_utils::CallToolError;
use tokio::sync::OnceCell;

use nab::session::SessionEntry;
use nab::{AcceleratedClient, SessionStore};

use crate::helpers::CookieSelector;

// ─── Global singletons ────────────────────────────────────────────────────────

/// Process-wide `AcceleratedClient` — connection pool shared by all tools.
static CLIENT: OnceCell<AcceleratedClient> = OnceCell::const_new();

/// Return (or lazily create) the global `AcceleratedClient`.
///
/// It is guarded under the environment's SSRF policy (MIK-11358): any send
/// that does not go through `request_safe` still cannot reach a disallowed
/// address. A tool's per-call relaxation is carried by `request_safe`, whose
/// hops are pinned to the address that call's policy approved.
pub async fn get_client() -> &'static AcceleratedClient {
    CLIENT
        .get_or_init(|| async {
            AcceleratedClient::new_guarded(
                nab::SsrfPolicy::from_env(),
                nab::Redirects::Follow,
                &nab::Route::Environment,
            )
            .expect("Failed to create HTTP client")
        })
        .await
}

/// Process-wide `SessionStore` — cookie jars keyed by session name.
static SESSION_STORE: OnceCell<SessionStore> = OnceCell::const_new();

pub(crate) async fn get_session_store() -> &'static SessionStore {
    SESSION_STORE
        .get_or_init(|| async { SessionStore::new() })
        .await
}

// ─── Session helpers ──────────────────────────────────────────────────────────

/// Look up (or create) the named session, seeding it with browser cookies when
/// `seed_cookies` is non-empty.  Returns the session's entry; its client is
/// `entry.client()`. Hold the entry until the session is saved: a held
/// session is never evicted, so [`persist_session`] saves this very entry.
pub(crate) async fn resolve_session(
    name: &str,
    seed_cookies: Option<&str>,
    seed_url: &str,
) -> Result<SessionEntry, CallToolError> {
    let store = get_session_store().await;
    let seed = seed_cookies.filter(|s| !s.is_empty());
    store
        .get_or_create(name, seed, Some(seed_url))
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))
}

pub(crate) async fn persist_session(name: &str) -> Result<(), CallToolError> {
    let store = get_session_store().await;
    store
        .persist(name)
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))
}

/// What a request for a session refresh came to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SessionRefresh {
    /// `cookies` did not name a browser: the session is as it was.
    NotRequested,
    /// The named browser held no cookie for the site: nothing changed.
    NoneFound(String),
    /// `stored` cookies were added to the session, which is saved; `refused`
    /// more the cookie store would not take (`0` stored: nothing changed).
    Imported { stored: usize, refused: usize },
}

impl SessionRefresh {
    /// The line the tool prints about it, if any.
    pub(crate) fn note(&self) -> Option<String> {
        match self {
            Self::NotRequested => None,
            Self::NoneFound(browser) => Some(format!(
                "   Session refresh: no cookies found in {browser} for this site; \
                 the session is unchanged\n"
            )),
            Self::Imported { stored, refused: 0 } => Some(format!(
                "   Session refresh: {stored} cookie(s) from the browser added to the session\n"
            )),
            Self::Imported { stored, refused } => Some(format!(
                "   Session refresh: {stored} of {} cookie(s) from the browser added to the \
                 session; {refused} refused by the cookie store\n",
                stored + refused
            )),
        }
    }
}

/// Adds the cookies of the browser the caller named in `cookies` to the named
/// session, before any request is sent, and saves it. A browser the refresh
/// does not accept, and a failed browser read, are errors that change nothing.
/// Omitted, `auto` and `none` do nothing (the session is seeded at creation as
/// before).
pub(crate) async fn refresh_session(
    name: &str,
    cookies: Option<&str>,
    url: &str,
) -> Result<SessionRefresh, CallToolError> {
    let CookieSelector::Named(browser) = CookieSelector::of(cookies) else {
        return Ok(SessionRefresh::NotRequested);
    };
    // The URL is judged before the browser is read or the session touched.
    crate::helpers::validate_tool_url(url)?;
    let store = get_session_store().await;
    let (stored, refused) = store
        .reseed(name, url, &browser)
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))?;
    if stored == 0 && refused == 0 {
        return Ok(SessionRefresh::NoneFound(browser));
    }
    if stored > 0 {
        persist_session(name).await?;
    }
    Ok(SessionRefresh::Imported { stored, refused })
}

/// Save the named session after a login. The login itself already happened,
/// so a failed save is reported as a warning in `output`, not as an error
/// that would hide the login's result. Returns whether the session was saved.
pub(crate) async fn save_login_session(name: &str, output: &mut String) -> bool {
    match persist_session(name).await {
        Ok(()) => true,
        Err(error) => {
            let _ = writeln!(
                output,
                "   Warning: the session '{name}' was not saved: {error}"
            );
            false
        }
    }
}

/// The client a login through the named session `name` uses: the session's
/// own client and cookie store, so cookies the login sets land in the session,
/// and the checked credential transport of [`AcceleratedClient::from_session`].
/// Returns the session's entry too, to hold until the session is saved (see
/// [`resolve_session`]). Notes the session, and a discarded older-format
/// session file, in `output`.
pub(crate) async fn session_login_client(
    name: &str,
    url: &str,
    output: &mut String,
) -> Result<(AcceleratedClient, SessionEntry), CallToolError> {
    let store = get_session_store().await;
    let entry = store
        .get_or_create(name, None, Some(url))
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))?;
    let _ = writeln!(output, "   Session: {name}");
    if store.take_discarded(name) {
        output.push_str(
            "   Note: this session was saved by an older nab and was discarded; \
             logging in again\n",
        );
    }
    let client = AcceleratedClient::from_session(&entry)
        .map_err(|e| CallToolError::from_message(e.to_string()))?;
    Ok((client, entry))
}

/// Build a temporary, unsaved session with its own cookie jar.
///
/// Used by non-session MCP flows that still need cookie seeding and `Set-Cookie`
/// persistence across multiple requests inside a single tool invocation.
pub(crate) fn build_transient_session(
    seed_cookies: Option<&str>,
    seed_url: &str,
) -> Result<SessionEntry, CallToolError> {
    let seed = seed_cookies.filter(|s| !s.is_empty());
    nab::session::build_transient_entry(seed, Some(seed_url))
        .map_err(|e| CallToolError::from_message(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::SessionRefresh;

    #[test]
    fn the_note_counts_the_cookies_the_store_refused() {
        let all = SessionRefresh::Imported {
            stored: 3,
            refused: 0,
        };
        assert!(all.note().expect("a note").contains("3 cookie(s)"));
        let some = SessionRefresh::Imported {
            stored: 1,
            refused: 2,
        };
        let note = some.note().expect("a note");
        assert!(note.contains("1 of 3"), "{note}");
        assert!(note.contains("2 refused"), "{note}");
    }
}
