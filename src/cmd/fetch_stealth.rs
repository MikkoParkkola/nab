// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! `nab fetch --stealth` (MIK-6365): fetch through the browser-handshake client
//! for a host the operator lists, and refuse everything else before any
//! request.
//!
//! The list is the environment variable `NAB_STEALTH_ALLOWLIST` (comma
//! separated host names), read from the environment only, never from a project
//! file or a page. The route is a GET over https to a listed host; no redirect
//! is followed (a redirect is the answer, named by status and target host); no
//! proxy; and only output a text response can honour. The library's own guard
//! (`request_impersonated_for`) checks the same list again, so the two matchers
//! must agree: edit both together.

// Without the impersonating client only the refusal is built.
#![cfg_attr(not(feature = "impersonate"), allow(dead_code))]

use std::net::SocketAddr;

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
    /// The existing address policy for the first URL (no private address); the
    /// address it approved, which the send connects to.
    async fn address_ok(&self, url: &str) -> Result<SocketAddr>;
    /// One GET through the impersonating client, connecting to `pinned`.
    async fn send(&self, url: &str, cookies: Option<&str>, pinned: SocketAddr) -> Result<Sent>;
}

/// Which client a fetch uses.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Route {
    Ordinary,
    Impersonating,
}

/// The host names in `text` (comma separated), lower-case, a trailing dot
/// dropped; an entry with a scheme, path, port, space or `@` is skipped, and so
/// is one with no dot (`com`, `test`): a typo must not list a whole suffix.
pub(super) fn parse_allowlist(text: &str) -> Vec<String> {
    text.split(',')
        .map(|entry| entry.trim().trim_end_matches('.').to_ascii_lowercase())
        .filter(|entry| {
            entry.contains('.')
                && entry.chars().any(|c| c.is_ascii_alphanumeric())
                && !entry.contains(|c: char| {
                    c.is_whitespace() || matches!(c, '/' | ':' | '@' | '?' | '#' | '\\' | '*')
                })
        })
        .collect()
}

/// Whether `host` equals a list entry or sits below one.
fn listed(list: &[String], host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    !host.is_empty()
        && list.iter().any(|entry| {
            entry.contains('.')
                && (host == *entry
                    || host
                        .strip_suffix(entry.as_str())
                        .is_some_and(|rest| rest.ends_with('.')))
        })
}

fn refused(why: &str) -> anyhow::Error {
    anyhow::anyhow!("--stealth: refused, {why}")
}

/// The client for `url`: the ordinary one without the flag, whatever the host.
pub(super) fn route(flag: bool, url: &str, list: &[String]) -> Result<Route> {
    if !flag {
        return Ok(Route::Ordinary);
    }
    let Ok(parsed) = url::Url::parse(url) else {
        return Err(refused("the URL is not a URL"));
    };
    if parsed.scheme() != "https" {
        return Err(refused(
            "the URL is not https (this route sends only over https)",
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(refused("the URL has user info"));
    }
    let host = parsed.host_str().unwrap_or_default();
    if !listed(list, host) {
        return Err(refused(&format!("{host} is not on NAB_STEALTH_ALLOWLIST")));
    }
    Ok(Route::Impersonating)
}

/// The first reason the command line rules the route out, if any: options the
/// text-only response cannot honour, a proxy, a method other than GET,
/// rendering, a batch, a warm-up.
pub(super) fn local_refusal(cfg: &FetchConfig, env_proxy: Option<&str>) -> Option<String> {
    let why = if cfg.batch_file.is_some()
        || cfg.render
        || cfg.render_dom
        || cfg.interactive
        || cfg.warmup_url.is_some()
    {
        "--batch, --render, --render-dom, --interactive and --warmup-url do not work with \
         --stealth"
    } else if cfg.pages.is_some() {
        "--pages does not work with --stealth"
    } else if super::fetch::typed_non_get_method(cfg) {
        // Exactly GET, in capitals: the route sends a GET and nothing else. A
        // POST that only `--data` implied is refused by the `--data` branch
        // below, which names the option the user passed.
        "a method other than GET (in capitals) cannot be sent on this route"
    } else if super::fetch::proxy_setting(cfg.proxy.as_deref(), cfg.tor, env_proxy).is_some() {
        "a proxy or Tor cannot be used on this route: the browser-handshake client connects \
         directly"
    } else if cfg.show_headers {
        "--headers cannot be shown: this route returns no response headers"
    } else if cfg.capture_cookies {
        "--capture-cookies cannot be honoured: this route returns no cookies"
    } else if cfg.output_file.is_some() {
        "-o is not supported on this route yet: the page goes to stdout"
    } else if cfg.data.is_some()
        || !cfg.custom_headers.is_empty()
        || cfg.use_1password
        || cfg.auto_referer
        || cfg.raw_html
        || cfg.links
        || cfg.focus.is_some()
        || cfg.show_diff
        || cfg.max_output_tokens.is_some()
        || cfg.detect_labyrinth
    {
        "--data, --add-header, --1password, --auto-referer, --raw-html, --links, --focus, \
         --diff, --max-output-tokens and --detect-labyrinth are not applied on this route, so \
         they are refused instead of dropped"
    } else {
        return None;
    };
    Some(format!("--stealth: refused, {why}"))
}

/// The whole `--stealth` fetch: local refusals, the route, the address check,
/// then one send. The cookie header is looked up only after the others pass.
pub(super) async fn run(
    cfg: &FetchConfig,
    list: &[String],
    env_proxy: Option<&str>,
    cookies: impl FnOnce() -> Option<String>,
    transport: &impl Stealth,
) -> Result<Sent> {
    if let Some(message) = local_refusal(cfg, env_proxy) {
        bail!("{message}");
    }
    route(true, &cfg.url, list)?;
    let pinned = transport.address_ok(&cfg.url).await?;
    let header = cookies();
    transport.send(&cfg.url, header.as_deref(), pinned).await
}

/// `nab fetch --stealth URL`: the route, then the page in the asked format.
#[cfg(feature = "impersonate")]
pub(super) async fn cmd_stealth(cfg: &FetchConfig) -> Result<()> {
    let list = parse_allowlist(&std::env::var("NAB_STEALTH_ALLOWLIST").unwrap_or_default());
    let transport = real::Real {
        list: &list,
        policy: &cfg.ssrf_policy,
    };
    let started = std::time::Instant::now();
    let sent = run(
        cfg,
        &list,
        super::fetch::proxy_env_var(),
        || {
            let header = super::resolve_cookie_header(&cfg.cookies, &cfg.url);
            (!header.is_empty()).then_some(header)
        },
        &transport,
    )
    .await?;
    real::print(cfg, &sent, started)
}

/// A build without the impersonating client cannot offer the route.
#[cfg(not(feature = "impersonate"))]
pub(super) async fn cmd_stealth(cfg: &FetchConfig) -> Result<()> {
    let _ = cfg;
    bail!(
        "--stealth: refused, this build has no browser-handshake client (the impersonate \
         feature is off)"
    )
}

/// The production transport and the printing of its page.
#[cfg(feature = "impersonate")]
mod real {
    use std::time::Instant;

    use anyhow::Result;

    use super::{FetchConfig, Sent, SocketAddr, Stealth, refused};
    use crate::OutputFormat;
    use crate::cmd::output::{compact_line, json_document, output_body, write_stdout_line};

    /// The existing address policy, then the hidden library function that
    /// sends through the impersonating client.
    pub(super) struct Real<'a> {
        pub list: &'a [String],
        pub policy: &'a nab::SsrfPolicy,
    }

    impl Stealth for Real<'_> {
        async fn address_ok(&self, url: &str) -> Result<SocketAddr> {
            let parsed = url::Url::parse(url).map_err(|_| refused("the URL is not a URL"))?;
            let policy = self.policy.clone();
            // The name is looked up on a blocking thread, as the checked chain does.
            tokio::task::spawn_blocking(move || {
                nab::ssrf::validate_url_with_policy(&parsed, &policy)
            })
            .await?
            .map_err(|error| refused(&format!("the address policy refused the URL: {error}")))
        }

        async fn send(&self, url: &str, cookies: Option<&str>, pinned: SocketAddr) -> Result<Sent> {
            let response =
                nab::impersonate_client::request_impersonated_for(self.list, url, cookies, pinned)
                    .await?;
            Ok(Sent {
                status: response.status.as_u16(),
                content_type: response.content_type,
                body: response.body,
            })
        }
    }

    /// Print the response in the asked format. The page is the server's text:
    /// it goes through the content screen whatever the format.
    pub(super) fn print(cfg: &FetchConfig, sent: &Sent, started: Instant) -> Result<()> {
        let page =
            nab::content::ContentRouter::new().convert(sent.body.as_bytes(), &sent.content_type)?;
        let (text, notice) =
            nab::security::guard_fetch_output_with_notice(&page.markdown, "cli_stealth", &cfg.url)?;
        if let Some(notice) = notice {
            diag!("{notice}");
        }
        if !(200..300).contains(&sent.status) {
            diag!("note: the site answered {}", sent.status);
        }
        let show = || output_body(&text, None, None, cfg.max_body, Some(&cfg.url));
        match cfg.format {
            OutputFormat::Full => show()?,
            OutputFormat::Compact => {
                write_stdout_line(&compact_line(
                    sent.status,
                    sent.body.len(),
                    started.elapsed(),
                ))?;
                show()?;
            }
            OutputFormat::Json => {
                let kind = nab::security::guard_server_url(&sent.content_type, "cli_stealth_type")?;
                let address = nab::security::guard_server_url(&cfg.url, "cli_stealth")?;
                let document =
                    json_document(&address, sent.status, &kind, &text, started.elapsed());
                write_stdout_line(&serde_json::to_string(&document)?)?;
            }
        }
        for line in super::super::notice_lines(&page.notices) {
            diag!("{line}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
