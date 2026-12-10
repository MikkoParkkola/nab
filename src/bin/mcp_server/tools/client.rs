//! Shared HTTP client and session-store singletons for `nab-mcp` tools.
//!
//! Both `OnceCell` globals are initialised lazily on first use and live for the
//! process lifetime, so all tool invocations share the same connection pool.
//! Named sessions additionally persist their cookie jars to encrypted files
//! under `~/.nab/sessions/` on non-Windows platforms.

use rust_mcp_sdk::schema::schema_utils::CallToolError;
use tokio::sync::OnceCell;

use nab::{AcceleratedClient, SessionStore};

// ─── Global singletons ────────────────────────────────────────────────────────

/// Process-wide `AcceleratedClient` — connection pool shared by all tools.
static CLIENT: OnceCell<AcceleratedClient> = OnceCell::const_new();

/// Return (or lazily create) the global `AcceleratedClient`.
pub async fn get_client() -> &'static AcceleratedClient {
    CLIENT
        .get_or_init(|| async { AcceleratedClient::new().expect("Failed to create HTTP client") })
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
/// `seed_cookies` is non-empty.  Returns the session's dedicated `reqwest::Client`.
pub(crate) async fn resolve_session_client(
    name: &str,
    seed_cookies: Option<&str>,
    seed_url: &str,
) -> Result<reqwest::Client, CallToolError> {
    let store = get_session_store().await;
    let seed = seed_cookies.filter(|s| !s.is_empty());
    let entry = store
        .get_or_create(name, seed, Some(seed_url))
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))?;
    Ok(entry.client)
}

/// The named session's client for a login at `login_url`, with `cookies`
/// added to the session's jar for that site (`Path=/`) whether the session
/// is new, live or reloaded. The login then sends cookies only through the
/// jar, so cookies the site sets during it are sent with these.
pub(crate) async fn login_session_client(
    name: &str,
    cookies: Option<&str>,
    login_url: &str,
) -> Result<reqwest::Client, CallToolError> {
    use reqwest::cookie::CookieStore;

    let entry = get_session_store()
        .await
        .get_or_create(name, None, Some(login_url))
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))?;
    if let Some(cookies) = cookies
        && let Ok(url) = url::Url::parse(login_url)
    {
        let values: Vec<reqwest::header::HeaderValue> = cookies
            .split(';')
            .map(str::trim)
            .filter(|pair| pair.contains('='))
            .filter_map(|pair| format!("{pair}; Path=/").parse().ok())
            .collect();
        entry.jar.set_cookies(&mut values.iter(), &url);
    }
    Ok(entry.client)
}

pub(crate) async fn persist_session(name: &str) -> Result<(), CallToolError> {
    let store = get_session_store().await;
    store
        .persist(name)
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))
}

/// Build a temporary per-call client with its own cookie jar.
///
/// Used by non-session MCP flows that still need cookie seeding and `Set-Cookie`
/// persistence across multiple requests inside a single tool invocation.
pub(crate) async fn build_transient_client(
    seed_cookies: Option<&str>,
    seed_url: &str,
) -> Result<reqwest::Client, CallToolError> {
    let seed = seed_cookies.filter(|s| !s.is_empty());
    let entry = nab::session::build_transient_entry(seed, Some(seed_url))
        .map_err(|e| CallToolError::from_message(e.to_string()))?;
    Ok(entry.client)
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::cookie::CookieStore;

    #[tokio::test]
    async fn login_cookies_reach_a_session_that_already_exists() {
        let name = "login-cookie-import-test";
        let login_url = "https://login.example/auth/login";
        // The session exists before the login brings cookies.
        login_session_client(name, None, login_url).await.unwrap();

        login_session_client(name, Some("seed=1; other=2"), login_url)
            .await
            .unwrap();

        let entry = get_session_store()
            .await
            .get_or_create(name, None, None)
            .await
            .unwrap();
        // Sent to the form's action on another path of the same site.
        let action = url::Url::parse("https://login.example/session").unwrap();
        let sent = entry.jar.cookies(&action).expect("cookies for the site");
        let mut pairs: Vec<&str> = sent.to_str().unwrap().split("; ").collect();
        pairs.sort_unstable();
        assert_eq!(pairs, ["other=2", "seed=1"]);
    }
}
