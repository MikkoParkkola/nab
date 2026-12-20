// Cast-precision and float-comparison lints are noise in audio/PDF processing
// code where exact precision is irrelevant and the casts are intentional.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_lossless,
    clippy::float_cmp
)]
// Test code may print with `eprintln!`. Library code writes no diagnostics to
// stderr; one that needs to defines a `diag!` (a `writeln!` to stderr whose
// failed write is ignored), as the binaries do, since `eprintln!` panics then.
#![cfg_attr(test, allow(clippy::disallowed_macros))]
// Stdout belongs to the caller: library code does not use `println!`/`print!`
// (they also panic when stdout cannot be written). Prompts go to stderr. The
// lint covers the print macros only, not a direct `io::stdout()` write.
#![cfg_attr(not(test), deny(clippy::print_stdout))]

//! `nab` - Multimodal web microfetch for LLM agents
//!
//! # Features
//!
//! - **HTTP Acceleration**: HTTP/2 multiplexing, TLS 1.3, Brotli/Zstd compression
//! - **Browser Fingerprinting**: Realistic Chrome/Firefox/Safari profiles
//! - **Authentication**: 1Password CLI integration, cookie extraction
//! - **JavaScript**: `QuickJS` engine with minimal DOM
//!
//! # Example
//!
//! ```rust,no_run
//! use nab::AcceleratedClient;
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     let client = AcceleratedClient::new()?;
//!     let html = client.fetch_text("https://example.com").await?;
//!     println!("Fetched {} bytes", html.len());
//!     Ok(())
//! }
//! ```

pub mod error;

/// Internal implementation modules — not stable public API.
#[doc(hidden)]
pub mod analyze;
/// Internal implementation modules — not stable public API.
#[doc(hidden)]
pub mod annotate;
pub mod api_discovery;
pub mod arena;
pub mod auth;
#[cfg(any(feature = "browser", feature = "browser-launcher"))]
pub mod browser;
pub mod browser_detect;
pub mod content;
pub mod detect;
/// Internal implementation modules — not stable public API.
#[doc(hidden)]
pub mod fetch_bridge;
pub mod fingerprint;
pub mod form;
pub mod http3_client;
pub mod http_client;
#[cfg(feature = "impersonate")]
pub mod impersonate_client;
/// Internal implementation modules — not stable public API.
#[doc(hidden)]
pub mod js_engine;
pub mod login;
pub mod mfa;
pub mod plugin;
pub mod prefetch;
pub mod rate_limit;
/// Per-render SSRF proxy for browser renders; used by nab's own CLI only.
#[doc(hidden)]
pub mod render_proxy;
/// One browser render over a raw CDP connection, shared by the `nab browser`
/// command and the library's browser renders; used by nab itself only.
#[doc(hidden)]
pub mod render_session;
pub mod robots;
pub mod security;
pub mod session;
pub mod site;
pub mod ssrf;
pub mod stream;
/// Task-engine schema (experimental). Feature-gated; shared by the `nab` CLI
/// executor and the `nab-mcp` self-contained loop.
#[cfg(feature = "task")]
pub mod task;
/// Daily heartbeat. Release builds only. Not a stable library API.
#[doc(hidden)]
pub mod telemetry;
/// Loopback servers for unit tests (MIK-11469).
#[cfg(test)]
mod test_loopback;
/// A scripted proxy for unit tests of the checked request path (MIK-11415).
#[cfg(test)]
mod test_proxy;
/// TLS trust policy shared by every rustls connection.
// Warnings in the trust policy are errors on every platform, including the
// Windows CI job that does not set -Dwarnings crate-wide.
#[deny(warnings)]
pub mod tls;
pub mod url_class;
/// Internal implementation modules — not stable public API.
#[doc(hidden)]
pub mod util;
pub mod waf;
pub mod watch;
pub mod webmcp;
pub mod websocket;

pub use error::NabError;

pub use api_discovery::{ApiDiscovery, ApiEndpoint};
pub use auth::{
    CookieSource, Credential, CredentialRetriever, CredentialSource, OnePasswordAuth, OtpCode,
    OtpRetriever, OtpSource,
};
#[cfg(any(feature = "browser", feature = "browser-launcher"))]
pub use browser::open_and_wait;
#[cfg(feature = "browser")]
pub use browser::{BrowserLogin, Cookie};
pub use browser_detect::{BrowserType, detect_default_browser};
pub use fingerprint::{
    BrowserProfile, chrome_profile, firefox_profile, random_profile, safari_profile,
};
pub use form::{Form, parse_field_args};
#[doc(hidden)]
pub use http_client::CookieCarry;
pub use http_client::{
    AcceleratedClient, Redirects, Route, SafeFetchConfig, SafeFetchResponse, SafeRequestOptions,
    TOR_PROXY_URL,
};
pub use http3_client::Http3Client;
#[cfg(feature = "http3")]
pub use http3_client::Http3Response;
#[doc(hidden)]
pub use login::LoginResponse;
pub use login::{LoginFlow, LoginResult, login_needs_saved_login};
pub use mfa::{MfaHandler, MfaResult, MfaType, NotificationConfig, detect_mfa_type};
pub use prefetch::{EarlyHintLink, EarlyHints, extract_link_hints};
// MIK-11472: PrefetchManager is deprecated and stays exported until the next
// breaking release; the removal PR deletes this attribute with the line.
#[allow(deprecated)]
pub use prefetch::PrefetchManager;
pub use session::{MAX_SESSIONS, SessionStore, get_session_dir};
pub use ssrf::{
    ALLOW_PRIVATE_ENV, ALLOWLIST_ENV, DEFAULT_MAX_BODY_SIZE, DEFAULT_MAX_REDIRECTS, IpCidr,
    SsrfPolicy, extract_mapped_ipv4, is_denied_ipv4, is_denied_ipv4_with_policy, is_denied_ipv6,
    is_denied_ipv6_with_policy, resolve_and_validate, resolve_and_validate_with_policy,
    validate_ip, validate_ip_with_policy, validate_redirect_target,
    validate_redirect_target_with_policy, validate_url, validate_url_with_policy,
};
pub use stream::{StreamBackend, StreamInfo, StreamProvider};
pub use watch::{AddOptions, Watch, WatchEvent, WatchId, WatchManager, WatchOptions};
pub use webmcp::{
    DiscoveryResult, McpManifest, McpTool, extract_link_href, parse_manifest_bytes,
    resolve_manifest_url, well_known_url,
};
pub use websocket::{JsonRpcWebSocket, WebSocket, WebSocketMessage};

/// Version of nab
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
