// SPDX-License-Identifier: MIT
#![allow(clippy::doc_markdown)]

//! `nab linkedin export` — automated LinkedIn data archive request and
//! retrieval. See `src/site/linkedin/export.rs` for the protocol details.
//!
//! Workflow:
//! 1. Resolve cookies for `www.linkedin.com`, where LinkedIn stores
//!    auth-critical cookies such as `li_at` and `JSESSIONID`.
//! 2. Extract csrf-token from JSESSIONID.
//! 3. POST the archive request (FAST or FULL).
//! 4. If `--wait` is set: poll the settings page on exponential backoff
//!    until the archive is ready, then download. Otherwise: print the
//!    request-id-shaped status and exit.

use std::path::PathBuf;
#[cfg(feature = "impersonate")]
use std::time::{Duration, Instant};

#[cfg(feature = "impersonate")]
use anyhow::Context;
use anyhow::{Result, bail};
#[cfg(feature = "impersonate")]
use tokio::io::AsyncWriteExt;

#[cfg(feature = "impersonate")]
use nab::impersonate_client::{ImpersonatedMethod, request_impersonated};
#[cfg(feature = "impersonate")]
use nab::site::linkedin::export::{
    ArchiveKind, ArchiveStatus, DEFAULT_FORM_URL, DEFAULT_REQUEST_URL, csrf_from_cookies,
    next_poll_delay, poll_archive_status, request_archive,
};

/// Configuration for `cmd_linkedin_export`.
#[derive(Debug, Clone)]
#[cfg_attr(not(feature = "impersonate"), allow(dead_code))]
pub struct LinkedinExportConfig {
    /// `--cookies` browser flag (`auto`, `brave`, `chrome`, …, `none`).
    pub cookies: String,
    /// Archive kind: `fast` (~10 min) or `full` (~24 h).
    pub kind: ArchiveKindArg,
    /// Where to write the downloaded ZIP. When `None` and `--wait` set,
    /// derives `~/Downloads/linkedin-export-YYYYMMDD-HHMMSS.zip`.
    pub output: Option<PathBuf>,
    /// Block until the archive is ready and download it.
    /// When `false`, just kick off the request and exit.
    pub wait: bool,
    /// Initial poll interval seconds (exponential backoff up to `poll_max_secs`).
    pub poll_base_secs: u64,
    /// Cap on the polling interval.
    pub poll_max_secs: u64,
    /// Total wallclock cap. Default 26 h (covers a FULL request that drags).
    pub max_wait_secs: u64,
    /// Override the status-page URL used for polling (escape hatch when
    /// LinkedIn rotates the path).
    pub form_url: Option<String>,
    /// Override the request POST URL (escape hatch when LinkedIn rotates the
    /// internal mysettings-api path).
    pub request_url: Option<String>,
    /// Override the JSON body (escape hatch when the field name rotates).
    /// Capture from Chrome DevTools → Network tab → click "Get a copy of your
    /// data" → copy the JSON payload.
    pub body_override: Option<String>,
    /// Skip the request POST and only poll. Useful when the request was
    /// fired earlier (web UI, prior `--no-wait` invocation).
    pub poll_only: bool,
}

#[derive(Debug, Clone, Copy)]
pub enum ArchiveKindArg {
    Fast,
    Full,
}

#[cfg(feature = "impersonate")]
impl From<ArchiveKindArg> for ArchiveKind {
    fn from(a: ArchiveKindArg) -> Self {
        match a {
            ArchiveKindArg::Fast => ArchiveKind::Fast,
            ArchiveKindArg::Full => ArchiveKind::Full,
        }
    }
}

impl Default for LinkedinExportConfig {
    fn default() -> Self {
        Self {
            cookies: "auto".to_string(),
            kind: ArchiveKindArg::Full,
            output: None,
            wait: false,
            poll_base_secs: 60,
            poll_max_secs: 600,
            max_wait_secs: 26 * 60 * 60,
            form_url: None,
            request_url: None,
            body_override: None,
            poll_only: false,
        }
    }
}

#[cfg(not(feature = "impersonate"))]
pub async fn cmd_linkedin_export(_cfg: LinkedinExportConfig) -> Result<()> {
    bail!(
        "nab linkedin export requires the `impersonate` feature.\n\
         Build with: cargo build --release --features impersonate"
    )
}

#[cfg(feature = "impersonate")]
pub async fn cmd_linkedin_export(cfg: LinkedinExportConfig) -> Result<()> {
    let browser = super::resolve_browser_name(&cfg.cookies);
    let form_url = cfg
        .form_url
        .as_deref()
        .unwrap_or(DEFAULT_FORM_URL)
        .to_string();
    let request_url = cfg
        .request_url
        .as_deref()
        .unwrap_or(DEFAULT_REQUEST_URL)
        .to_string();

    if !cfg.poll_only {
        diag!(
            "📨 Requesting LinkedIn data archive ({})…",
            match cfg.kind {
                ArchiveKindArg::Fast => "FAST, ~10 min",
                ArchiveKindArg::Full => "FULL, ~24 h",
            }
        );
        // The cookie and the CSRF token of the request being made: looked up
        // for this URL, not for the site's root.
        let (cookies, csrf) = destination_credentials(browser.as_deref(), &request_url)?;
        request_archive(
            &cookies,
            &csrf,
            cfg.kind.into(),
            &request_url,
            cfg.body_override.as_deref(),
        )
        .await?;
        diag!("✅ Archive request submitted.");
    }

    if !cfg.wait {
        diag!(
            "ℹ️  Skip --wait set. Re-run with `nab linkedin export --poll-only --wait` \
             once you receive the LinkedIn email confirmation, or set --wait now \
             to block in this process."
        );
        return Ok(());
    }

    let download_url = wait_for_ready(browser.as_deref(), &form_url, &cfg).await?;
    // The server chose this URL: it must be https and pass the SSRF policy
    // before anything is sent, and it gets a cookie only when it is on the
    // origin of the status page the user asked for.
    check_download_url(&download_url, &nab::SsrfPolicy::from_env())?;
    let download_cookies =
        super::cookie_header_for_destination(&cfg.cookies, &download_url, &form_url);
    let dest = resolve_output_path(cfg.output.as_deref())?;

    diag!("⬇️  Downloading archive → {}", dest.display());
    download_to_file(&download_url, &download_cookies, &dest).await?;
    diag!("✅ Saved {}", dest.display());

    Ok(())
}

/// The cookie header and CSRF token for a request to `url`: the cookies are
/// looked up for that URL, and the token is read from that header, so each
/// destination carries its own.
///
/// # Errors
/// Fails when the browser holds no cookie for the URL, or none that carries a
/// CSRF token.
#[cfg(feature = "impersonate")]
fn destination_credentials(browser: Option<&str>, url: &str) -> Result<(String, String)> {
    let cookies = nab::util::resolve_cookie_header_for_url(url, browser);
    credentials_from_header(cookies, url, browser)
}

/// [`destination_credentials`] from an already resolved header.
#[cfg(feature = "impersonate")]
fn credentials_from_header(
    cookies: String,
    url: &str,
    browser: Option<&str>,
) -> Result<(String, String)> {
    if cookies.trim().is_empty() {
        bail!(
            "no cookies for {url} — log into LinkedIn in {} first, \
             then re-run with --cookies {}",
            browser.unwrap_or("your browser"),
            browser.unwrap_or("auto")
        );
    }
    let csrf = csrf_from_cookies(&cookies)?;
    Ok((cookies, csrf))
}

/// The archive's download URL is chosen by the server: refuse one that is not
/// https, or that the SSRF policy refuses, before a request is built.
///
/// # Errors
/// Fails with a message naming which of the two checks refused it.
#[cfg(feature = "impersonate")]
fn check_download_url(url: &str, policy: &nab::SsrfPolicy) -> Result<()> {
    let parsed = url::Url::parse(url).with_context(|| format!("invalid download URL {url}"))?;
    if parsed.scheme() != "https" {
        bail!("the download URL is not https: {url}");
    }
    nab::ssrf::validate_url_with_policy(&parsed, policy)?;
    Ok(())
}

#[cfg(feature = "impersonate")]
async fn wait_for_ready(
    browser: Option<&str>,
    form_url: &str,
    cfg: &LinkedinExportConfig,
) -> Result<String> {
    let (cookies, csrf) = destination_credentials(browser, form_url)?;
    let (cookies, csrf, form_url) = (cookies.as_str(), csrf.as_str(), form_url);
    let started = Instant::now();
    let total_cap = Duration::from_secs(cfg.max_wait_secs);
    let mut attempt: u32 = 0;

    loop {
        let elapsed = started.elapsed();
        if elapsed >= total_cap {
            bail!(
                "timed out after {}s waiting for LinkedIn archive (cap: {}s)",
                elapsed.as_secs(),
                cfg.max_wait_secs
            );
        }

        let (status, _resp) = poll_archive_status(cookies, csrf, form_url).await?;
        match status {
            ArchiveStatus::Ready { download_url } => return Ok(download_url),
            ArchiveStatus::Pending { message } => {
                let delay = next_poll_delay(attempt, cfg.poll_base_secs, cfg.poll_max_secs);
                diag!(
                    "⏳ {} | next poll in {}s ({} elapsed)",
                    message.as_deref().unwrap_or("archive pending"),
                    delay.as_secs(),
                    fmt_elapsed(elapsed)
                );
                tokio::time::sleep(delay).await;
                attempt = attempt.saturating_add(1);
            }
        }
    }
}

#[cfg(feature = "impersonate")]
async fn download_to_file(url: &str, cookies: &str, dest: &std::path::Path) -> Result<()> {
    let resp = request_impersonated(
        ImpersonatedMethod::Get,
        url,
        (!cookies.is_empty()).then_some(cookies),
        None,
        None,
    )
    .await
    .with_context(|| format!("download GET failed for {url}"))?;

    if !resp.status.is_success() {
        bail!(
            "download GET returned HTTP {} for {}",
            resp.status.as_u16(),
            url
        );
    }

    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("create_dir_all {}", parent.display()))?;
    }

    let mut file = tokio::fs::File::create(dest)
        .await
        .with_context(|| format!("create {}", dest.display()))?;
    file.write_all(resp.body.as_bytes())
        .await
        .with_context(|| format!("write {}", dest.display()))?;
    file.flush().await?;
    Ok(())
}

#[cfg(feature = "impersonate")]
fn resolve_output_path(explicit: Option<&std::path::Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    let downloads = dirs::download_dir()
        .or_else(dirs::home_dir)
        .context("could not resolve a Downloads directory and home dir is unset")?;
    let stamp = export_stamp(time::OffsetDateTime::now_utc());
    Ok(downloads.join(format!("linkedin-export-{stamp}.zip")))
}

/// `YYYYMMDD-HHMMSS`, zero-padded, for export file names.
#[cfg(feature = "impersonate")]
fn export_stamp(t: time::OffsetDateTime) -> String {
    t.format(time::macros::format_description!(
        "[year][month][day]-[hour][minute][second]"
    ))
    .unwrap_or_default()
}

#[cfg(feature = "impersonate")]
fn fmt_elapsed(d: Duration) -> String {
    let s = d.as_secs();
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let sec = s % 60;
    if h > 0 {
        format!("{h}h{m:02}m")
    } else {
        format!("{m}m{sec:02}s")
    }
}

#[cfg(all(test, feature = "impersonate"))]
mod tests {
    use super::*;

    #[test]
    fn export_stamp_is_zero_padded() {
        let t = time::macros::datetime!(2026-01-02 03:04:05 UTC);
        assert_eq!(export_stamp(t), "20260102-030405");
    }

    #[test]
    fn fmt_elapsed_under_hour() {
        assert_eq!(fmt_elapsed(Duration::from_secs(125)), "2m05s");
    }

    #[test]
    fn fmt_elapsed_over_hour() {
        assert_eq!(
            fmt_elapsed(Duration::from_secs(3 * 3600 + 12 * 60 + 7)),
            "3h12m"
        );
    }

    #[test]
    fn default_config_is_full_no_wait() {
        let c = LinkedinExportConfig::default();
        assert!(matches!(c.kind, ArchiveKindArg::Full));
        assert!(!c.wait);
        assert!(!c.poll_only);
        assert_eq!(c.poll_base_secs, 60);
        assert_eq!(c.poll_max_secs, 600);
    }

    #[test]
    fn resolve_output_path_uses_explicit_when_given() {
        let p = PathBuf::from("/tmp/explicit.zip");
        let resolved = resolve_output_path(Some(&p)).unwrap();
        assert_eq!(resolved, p);
    }

    #[test]
    fn resolve_output_path_default_has_correct_shape() {
        let resolved = resolve_output_path(None).unwrap();
        let name = resolved.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("linkedin-export-"));
        assert!(name.ends_with(".zip"));
    }

    // Written with the code, not RED: the LinkedIn flow cannot run against a
    // local listener (the impersonating client takes LinkedIn's https hosts only).

    #[test]
    fn each_destination_takes_its_csrf_token_from_its_own_header() {
        let request = credentials_from_header(
            "JSESSIONID=\"ajax:req\"; li_at=a".into(),
            "https://www.linkedin.com/mysettings-api/request",
            None,
        )
        .unwrap();
        let form = credentials_from_header(
            "JSESSIONID=\"ajax:form\"; li_at=a".into(),
            "https://www.linkedin.com/mypreferences/d/download-my-data",
            None,
        )
        .unwrap();
        assert_eq!(request.1, "ajax:req");
        assert_eq!(form.1, "ajax:form");
        assert_ne!(request.1, form.1);
    }

    #[test]
    fn a_destination_with_no_cookie_is_refused_naming_the_url() {
        let error =
            credentials_from_header("  ".into(), "https://www.linkedin.com/x", Some("chrome"))
                .unwrap_err()
                .to_string();
        assert!(error.contains("https://www.linkedin.com/x"), "{error}");
    }

    #[test]
    fn the_download_url_must_be_https_and_pass_the_policy_each_on_its_own() {
        let policy = nab::SsrfPolicy::deny_all();
        // A public address over http: the policy admits it, https refuses it.
        let plain = check_download_url("http://93.184.216.34/archive.zip", &policy)
            .unwrap_err()
            .to_string();
        assert!(plain.contains("not https"), "{plain}");
        // A private address over https: https admits it, the policy refuses it.
        let private = check_download_url("https://10.0.0.5/archive.zip", &policy)
            .unwrap_err()
            .to_string();
        assert!(!private.contains("not https"), "{private}");
        assert!(private.contains("denied"), "{private}");
        // A public https address passes both.
        assert!(check_download_url("https://93.184.216.34/archive.zip", &policy).is_ok());
    }
}
