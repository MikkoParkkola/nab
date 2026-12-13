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
