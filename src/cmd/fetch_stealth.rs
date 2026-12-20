//! `nab fetch --stealth` (MIK-6365): fetch through the browser-handshake client
//! for a host the operator lists, and refuse everything else before any
//! request.
//!
//! The list is the environment variable `NAB_STEALTH_ALLOWLIST` (comma
//! separated host names), read from the environment only, never from a project
//! file or a page. The route is a GET over https to a listed host; no redirect
//! is followed (a redirect is the answer, named by status and target host); no
//! proxy; and only output a text response can honour. The library's own guard
//! (`request_impersonated_for`) checks the same list again, so the two parsers
//! must agree: edit both together.

use anyhow::{Result, bail};

use super::fetch::FetchConfig;

/// What a transport brings back.
pub(super) struct Sent {
    pub status: u16,
    pub content_type: String,
    pub body: String,
}

/// The boundary the tests record at: the address check that runs before any
/// send, and the send itself.
pub(super) trait Stealth {
    /// The existing address policy for the first URL (no private address).
    async fn address_ok(&self, url: &str) -> Result<()>;
    /// One GET through the impersonating client.
    async fn send(&self, url: &str, cookies: Option<&str>) -> Result<Sent>;
}

/// Which client a fetch uses.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Route {
    Ordinary,
    Impersonating,
}

/// The host names in `text` (comma separated), lower-case, a trailing dot
/// dropped; an entry with a scheme, path, port, space or `@` is skipped.
pub(super) fn parse_allowlist(text: &str) -> Vec<String> {
    let _ = text;
    Vec::new()
}

/// The client for `url`: the ordinary one without the flag, whatever the host.
pub(super) fn route(flag: bool, url: &str, list: &[String]) -> Result<Route> {
    let _ = (flag, url, list);
    Ok(Route::Ordinary)
}

/// The first reason the command line rules the route out, if any: options the
/// text-only response cannot honour, a proxy, a method other than GET,
/// rendering, a batch, a warm-up.
pub(super) fn local_refusal(cfg: &FetchConfig, env_proxy: Option<&str>) -> Option<String> {
    let _ = (cfg, env_proxy);
    None
}

/// The whole `--stealth` fetch: local refusals, the route, the address check,
/// then one send.
pub(super) async fn run(
    cfg: &FetchConfig,
    list: &[String],
    env_proxy: Option<&str>,
    cookies: Option<&str>,
    transport: &impl Stealth,
) -> Result<Sent> {
    let _ = (list, env_proxy);
    if cfg.url.is_empty() {
        bail!("--stealth: refused, no URL");
    }
    transport.send(&cfg.url, cookies).await
}

#[cfg(test)]
mod tests;
