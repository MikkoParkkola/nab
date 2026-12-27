// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
#![allow(clippy::doc_markdown)]

//! `nab linkedin export` — automated LinkedIn data archive request and
//! retrieval. See `src/site/linkedin/export.rs` for the protocol details.
//!
//! Workflow:
//! 1. For each request it makes (the archive POST, every status poll) resolve
//!    the cookies for that request's own URL, and read the csrf-token from
//!    that header (JSESSIONID).
//! 2. POST the archive request (FAST or FULL).
//! 3. If `--wait` is set: poll the settings page on exponential backoff
//!    until the archive is ready, then download. The download URL is chosen by
//!    the server: it must be https and pass the SSRF policy, and it gets a
//!    cookie only on the status page's origin. Otherwise: print the
//!    request-id-shaped status and exit.

use std::path::PathBuf;
#[cfg(feature = "impersonate")]
use std::time::Duration;
// The wait loop reads this clock for its cap, so a test with a paused tokio
// clock (start_paused) controls it; in production it is the same monotonic
// clock as std's (MIK-11462).
#[cfg(feature = "impersonate")]
use tokio::time::Instant;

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
        let (cookies, csrf) = destination_credentials(
            browser.as_deref(),
            &request_url,
            nab::util::resolve_cookie_header_for_url,
        )?;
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

/// The cookie header and CSRF token for a request to `url`: `resolve` looks the
/// cookies up for that URL (a parameter so a test can see which URL it is
/// asked for), and the token is read from that header, so each destination
/// carries its own.
///
/// # Errors
/// Fails when the browser holds no cookie for the URL, or none that carries a
/// CSRF token.
#[cfg(feature = "impersonate")]
fn destination_credentials(
    browser: Option<&str>,
    url: &str,
    resolve: impl Fn(&str, Option<&str>) -> String,
) -> Result<(String, String)> {
    let cookies = resolve(url, browser);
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

/// The archive's download URL is chosen by the server, and its query string
/// can hold a signed token: no message here prints more than scheme and host.
#[cfg(feature = "impersonate")]
fn download_label(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| {
            parsed
                .host_str()
                .map(|host| format!("{}://{host}", parsed.scheme()))
        })
        .unwrap_or_else(|| "the download URL".to_owned())
}

/// The archive's download URL is chosen by the server: refuse one that is not
/// https, or that the SSRF policy refuses, before a request is built.
///
/// # Errors
/// Fails with a fixed sentence naming which of the two checks refused it, and
/// the scheme and host of the URL, never the whole of it: no upstream error
/// text is passed on, as it can quote the URL in another form.
#[cfg(feature = "impersonate")]
fn check_download_url(url: &str, policy: &nab::SsrfPolicy) -> Result<()> {
    let label = download_label(url);
    let parsed = url::Url::parse(url).map_err(|_| anyhow::anyhow!("invalid download URL"))?;
    if parsed.scheme() != "https" {
        bail!("the download URL is not https: {label}");
    }
    if nab::ssrf::validate_url_with_policy(&parsed, policy).is_err() {
        bail!("the download URL is refused by the SSRF policy: {label}");
    }
    Ok(())
}

#[cfg(feature = "impersonate")]
async fn wait_for_ready(
    browser: Option<&str>,
    form_url: &str,
    cfg: &LinkedinExportConfig,
) -> Result<String> {
    wait_for_ready_with(
        browser,
        form_url,
        cfg,
        nab::util::resolve_cookie_header_for_url,
        |cookies, csrf, url| async move {
            poll_archive_status(&cookies, &csrf, &url)
                .await
                .map(|(status, _response)| status)
        },
    )
    .await
}

/// The wait loop of [`wait_for_ready`], with the cookie lookup (`resolve`) and
/// one status poll (`poll`, given the cookie header, the CSRF token and the
/// status URL) passed in, so a test can script both.
#[cfg(feature = "impersonate")]
async fn wait_for_ready_with<R, P, F>(
    browser: Option<&str>,
    form_url: &str,
    cfg: &LinkedinExportConfig,
    resolve: R,
    mut poll: P,
) -> Result<String>
where
    R: Fn(&str, Option<&str>) -> String,
    P: FnMut(String, String, String) -> F,
    F: std::future::Future<Output = Result<ArchiveStatus>>,
{
    let started = Instant::now();
    let total_cap = Duration::from_secs(cfg.max_wait_secs);
    let mut attempt: u32 = 0;
    let mut credentials: Option<(String, String)> = None;

    loop {
        let elapsed = started.elapsed();
        if elapsed >= total_cap {
            bail!(
                "timed out after {}s waiting for LinkedIn archive (cap: {}s)",
                elapsed.as_secs(),
                cfg.max_wait_secs
            );
        }

        // Each poll takes the browser's current cookie and CSRF token: a wait
        // of hours outlives a rotated session. A lookup that comes back empty
        // later (the browser is closed, the store is locked) does not end a
        // wait that was running: the last good pair is used.
        match destination_credentials(browser, form_url, &resolve) {
            Ok(fresh) => credentials = Some(fresh),
            Err(error) if credentials.is_none() => return Err(error),
            Err(_) => diag!("ℹ️  No fresh cookie for this poll; using the last one."),
        }
        let Some((cookies, csrf)) = credentials.as_ref() else {
            bail!("no cookie for the status page");
        };
        let status = poll(cookies.clone(), csrf.clone(), form_url.to_owned()).await?;
        match status {
            ArchiveStatus::Ready { download_url } => return Ok(download_url),
            ArchiveStatus::Pending { message } => {
                let delay = next_poll_delay(attempt, cfg.poll_base_secs, cfg.poll_max_secs);
                // One reading of the clock for the time left and the time
                // printed, taken after the poll.
                let after = started.elapsed();
                let remaining = total_cap.saturating_sub(after);
                diag!(
                    "{}",
                    pending_line(message.as_deref(), delay, remaining, after)
                );
                // Never sleep past the cap: the line above took time too, so
                // the time left is read again right before the sleep. With
                // nothing left the sleep is zero and the next turn ends the
                // wait with the usual error (MIK-11462).
                let left = total_cap.saturating_sub(started.elapsed());
                tokio::time::sleep(delay.min(left)).await;
                attempt = attempt.saturating_add(1);
            }
        }
    }
}

/// The status line of a pending archive: the message, and when the next poll
/// is. The next poll is announced only when `delay` fits before the cap
/// (`remaining` is the time left): a delay equal to what is left, or longer,
/// ends the wait at the cap and no poll follows.
#[cfg(feature = "impersonate")]
fn pending_line(
    message: Option<&str>,
    delay: Duration,
    remaining: Duration,
    elapsed: Duration,
) -> String {
    let next = (delay < remaining).then(|| format!(" | next poll in {}s", delay.as_secs()));
    // The message is the site's own text: URLs reduced, then the screen.
    let message = message.map(|text| super::cli_error::shown_error_text(&text));
    format!(
        "⏳ {}{} ({} elapsed)",
        message.as_deref().unwrap_or("archive pending"),
        next.unwrap_or_default(),
        fmt_elapsed(elapsed)
    )
}

#[cfg(feature = "impersonate")]
async fn download_to_file(url: &str, cookies: &str, dest: &std::path::Path) -> Result<()> {
    let resp = request_impersonated(
        ImpersonatedMethod::Get,
        url,
        super::non_empty(cookies),
        None,
        None,
    )
    .await
    // The error's own text can quote the URL (in this form or another): only
    // the stage and the scheme and host are reported.
    .map_err(|_| anyhow::anyhow!("download GET failed for {}", download_label(url)))?;

    if !resp.status.is_success() {
        bail!(
            "download GET returned HTTP {} for {}",
            resp.status.as_u16(),
            download_label(url)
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
    fn each_request_asks_for_the_cookie_of_its_own_url_and_takes_its_csrf_from_it() {
        // The resolver stands in for the browser: it answers per URL and
        // records the URL it was asked for, so a lookup for the site root, or
        // for the wrong URL, shows.
        let asked = std::cell::RefCell::new(Vec::new());
        let browser = |url: &str, _: Option<&str>| {
            asked.borrow_mut().push(url.to_owned());
            if url.contains("mysettings-api") {
                "JSESSIONID=\"ajax:req\"; li_at=a".to_owned()
            } else {
                "JSESSIONID=\"ajax:form\"; li_at=a".to_owned()
            }
        };
        let request_url = "https://www.linkedin.com/mysettings-api/request";
        let form_url = "https://www.linkedin.com/mypreferences/d/download-my-data";
        let request = destination_credentials(None, request_url, browser).unwrap();
        let form = destination_credentials(None, form_url, browser).unwrap();
        assert_eq!(request.1, "ajax:req");
        assert_eq!(form.1, "ajax:form");
        assert!(request.0.contains("ajax:req") && form.0.contains("ajax:form"));
        assert_eq!(*asked.borrow(), [request_url, form_url]);
    }

    #[test]
    fn a_destination_with_no_cookie_is_refused_naming_the_url() {
        let error = destination_credentials(
            Some("chrome"),
            "https://www.linkedin.com/x",
            |_: &str, _: Option<&str>| "  ".to_owned(),
        )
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
        assert!(private.contains("refused by the SSRF policy"), "{private}");
        // A public https address passes both.
        assert!(check_download_url("https://93.184.216.34/archive.zip", &policy).is_ok());
    }

    #[test]
    fn no_message_about_the_download_url_carries_its_query_string() {
        // Non-canonical spellings of a signed URL: the URL crate normalises
        // the host, the default port and the path, so a message built from a
        // string match on the raw text would miss them.
        let policy = nab::SsrfPolicy::deny_all();
        for url in [
            "http://93.184.216.34/a%2Fb.zip?sig=SECRET%20TOKEN-11441",
            "HTTP://93.184.216.34:80/A%2fB.zip?SIG=SECRET%20TOKEN-11441",
            "https://10.0.0.5:443/a%2Fb.zip?sig=SECRET%20TOKEN-11441",
            "HTTPS://10.0.0.5/a/../b.zip?sig=SECRET+TOKEN-11441",
        ] {
            let message = format!("{:#}", check_download_url(url, &policy).unwrap_err());
            let lower = message.to_ascii_lowercase();
            for leaked in ["secret", "token-11441", "sig=", "b.zip", "%2f"] {
                assert!(!lower.contains(leaked), "{url}: {message}");
            }
        }
    }

    // ─── the wait loop (MIK-11450 UPB.21) ───────────────────────────────────

    const STATUS_URL: &str = "https://www.linkedin.com/mypreferences/d/download-my-data";
    const ARCHIVE_URL: &str = "https://media.licdn.com/dms/archive.zip";

    /// Zero waits between polls, so a test runs at once.
    fn quick(max_wait_secs: u64) -> LinkedinExportConfig {
        LinkedinExportConfig {
            poll_base_secs: 0,
            poll_max_secs: 0,
            max_wait_secs,
            ..LinkedinExportConfig::default()
        }
    }

    fn session(token: &str) -> String {
        format!("JSESSIONID=\"ajax:{token}\"; li_at=a")
    }

    fn pending() -> ArchiveStatus {
        ArchiveStatus::Pending { message: None }
    }

    fn ready() -> ArchiveStatus {
        ArchiveStatus::Ready {
            download_url: ARCHIVE_URL.to_owned(),
        }
    }

    /// What one wait did: its answer, the (cookies, csrf, url) of every poll
    /// and the (url, browser) of every cookie lookup.
    struct Waited {
        answer: Result<String>,
        polls: Vec<(String, String, String)>,
        lookups: Vec<(String, Option<String>)>,
    }

    /// Runs the wait with the browser answering `lookups` in turn (then
    /// nothing) and the status page answering `script` in turn.
    async fn wait(cap: u64, lookups: &[String], script: Vec<Result<ArchiveStatus>>) -> Waited {
        wait_taking(cap, lookups, script, Duration::ZERO).await
    }

    /// [`wait`] with every poll taking `poll_takes` before it answers.
    async fn wait_taking(
        cap: u64,
        lookups: &[String],
        script: Vec<Result<ArchiveStatus>>,
        poll_takes: Duration,
    ) -> Waited {
        wait_with(quick(cap), lookups, script, poll_takes).await
    }

    /// [`wait_taking`] with the whole polling configuration given.
    async fn wait_with(
        cfg: LinkedinExportConfig,
        lookups: &[String],
        script: Vec<Result<ArchiveStatus>>,
        poll_takes: Duration,
    ) -> Waited {
        let answers = std::cell::RefCell::new(std::collections::VecDeque::from(lookups.to_vec()));
        let asked = std::cell::RefCell::new(Vec::new());
        let polls = std::cell::RefCell::new(Vec::new());
        let mut script = std::collections::VecDeque::from(script);
        let answer = tokio::time::timeout(
            Duration::from_secs(10),
            wait_for_ready_with(
                Some("chrome"),
                STATUS_URL,
                &cfg,
                |url: &str, browser: Option<&str>| {
                    asked
                        .borrow_mut()
                        .push((url.to_owned(), browser.map(str::to_owned)));
                    answers.borrow_mut().pop_front().unwrap_or_default()
                },
                |cookies, csrf, url| {
                    polls.borrow_mut().push((cookies, csrf, url));
                    let next = script.pop_front().expect("a poll the test scripted");
                    async move {
                        tokio::time::sleep(poll_takes).await;
                        next
                    }
                },
            ),
        )
        .await
        .expect("the wait ended");
        Waited {
            answer,
            polls: polls.into_inner(),
            lookups: asked.into_inner(),
        }
    }

    #[tokio::test]
    async fn every_poll_takes_the_browsers_current_cookie_and_token() {
        let lookups = [session("one"), session("two")];
        let waited = wait(60, &lookups, vec![Ok(pending()), Ok(ready())]).await;
        assert_eq!(waited.answer.expect("ready"), ARCHIVE_URL);
        assert_eq!(waited.polls.len(), 2);
        assert!(waited.polls[0].0.contains("ajax:one") && waited.polls[0].1 == "ajax:one");
        assert!(waited.polls[1].0.contains("ajax:two") && waited.polls[1].1 == "ajax:two");
        assert!(waited.polls.iter().all(|poll| poll.2 == STATUS_URL));
        // Each lookup is for the status page, in the browser the user named.
        let want = (STATUS_URL.to_owned(), Some("chrome".to_owned()));
        assert_eq!(waited.lookups, [want.clone(), want]);
    }

    #[tokio::test]
    async fn a_later_empty_lookup_keeps_the_last_good_pair() {
        let lookups = [session("one"), String::new(), "  ".to_owned()];
        let script = vec![Ok(pending()), Ok(pending()), Ok(ready())];
        let waited = wait(60, &lookups, script).await;
        assert_eq!(waited.answer.expect("ready"), ARCHIVE_URL);
        assert_eq!(waited.polls.len(), 3);
        // Every poll carries the cookie header and the token of the good lookup.
        assert!(
            waited
                .polls
                .iter()
                .all(|poll| poll.0 == session("one") && poll.1 == "ajax:one")
        );
    }

    #[tokio::test]
    async fn an_empty_first_lookup_ends_the_wait_with_no_poll() {
        let waited = wait(60, &[String::new()], Vec::new()).await;
        let error = waited
            .answer
            .expect_err("no cookie at the start")
            .to_string();
        assert!(error.contains(STATUS_URL), "{error}");
        assert!(waited.polls.is_empty(), "{:?}", waited.polls);
    }

    #[tokio::test]
    async fn the_wait_goes_on_while_the_archive_is_pending() {
        let lookups = [session("a"), session("b"), session("c")];
        let script = vec![Ok(pending()), Ok(pending()), Ok(ready())];
        let waited = wait(60, &lookups, script).await;
        assert_eq!(waited.answer.expect("ready"), ARCHIVE_URL);
        assert_eq!(waited.polls.len(), 3, "one poll per scripted answer");
    }

    #[tokio::test]
    async fn a_failed_poll_ends_the_wait_after_that_poll() {
        let lookups = [session("a"), session("b")];
        let script = vec![
            Err(anyhow::anyhow!("status returned HTTP 500")),
            Ok(ready()),
        ];
        let waited = wait(60, &lookups, script).await;
        let error = waited.answer.expect_err("the poll failed").to_string();
        assert!(error.contains("HTTP 500"), "{error}");
        assert_eq!(waited.polls.len(), 1, "no retry after a failed poll");
    }

    #[tokio::test]
    async fn the_total_cap_ends_the_wait() {
        let lookups = [session("a")];
        let waited = wait(0, &lookups, vec![Ok(pending())]).await;
        let error = waited.answer.expect_err("the cap passed").to_string();
        assert!(error.contains("timed out"), "{error}");
        assert!(waited.polls.is_empty(), "{:?}", waited.polls);
    }

    /// The cap is checked again before every poll, not once at the start: a
    /// poll that runs past it ends the wait.
    #[tokio::test]
    async fn the_cap_is_rechecked_after_a_poll_that_runs_past_it() {
        let lookups = [session("a"), session("b")];
        let script = vec![Ok(pending()), Ok(ready())];
        let takes = Duration::from_millis(1200);
        let waited = wait_taking(1, &lookups, script, takes).await;
        let error = waited.answer.expect_err("the cap passed").to_string();
        assert!(error.contains("timed out"), "{error}");
        assert_eq!(waited.polls.len(), 1, "one poll, then the cap");
    }

    // ─── the sleep never passes the cap (MIK-11462) ──────────────────────────
    //
    // These run on a paused tokio clock (start_paused): a sleep advances it by
    // exactly its length, so each test reads the exact time the wait took.

    /// A polling configuration: `cap` seconds in all, `delay` seconds between
    /// polls (the backoff base and its maximum).
    fn paced(cap: u64, delay: u64) -> LinkedinExportConfig {
        LinkedinExportConfig {
            poll_base_secs: delay,
            poll_max_secs: delay,
            max_wait_secs: cap,
            ..LinkedinExportConfig::default()
        }
    }

    /// Runs a wait on the paused clock and says how long it took.
    async fn timed(
        cfg: LinkedinExportConfig,
        script: Vec<Result<ArchiveStatus>>,
        poll_takes: Duration,
    ) -> (Waited, Duration) {
        let lookups = [session("a"), session("b"), session("c")];
        let start = tokio::time::Instant::now();
        let waited = wait_with(cfg, &lookups, script, poll_takes).await;
        (waited, start.elapsed())
    }

    fn timed_out(waited: &Waited) -> bool {
        waited
            .answer
            .as_ref()
            .err()
            .is_some_and(|error| error.to_string().contains("timed out"))
    }

    /// A delay longer than the time left is cut to it: with a cap of 1 s and
    /// delays of 5 s the wait ends at 1 s, after the one poll, not at 5 s.
    #[tokio::test(start_paused = true)]
    async fn a_delay_longer_than_the_cap_is_cut_to_the_cap() {
        let (waited, took) = timed(paced(1, 5), vec![Ok(pending())], Duration::ZERO).await;
        assert!(timed_out(&waited), "{:?}", waited.answer);
        assert_eq!(waited.polls.len(), 1);
        assert_eq!(took, Duration::from_secs(1));
    }

    /// The cut uses the time left after the poll, not the time left before
    /// it: a 0.5 s poll leaves 1.5 s of a 2 s cap, so the wait ends at 2 s.
    #[tokio::test(start_paused = true)]
    async fn the_cut_counts_the_time_the_poll_took() {
        let (waited, took) =
            timed(paced(2, 5), vec![Ok(pending())], Duration::from_millis(500)).await;
        assert!(timed_out(&waited), "{:?}", waited.answer);
        assert_eq!(waited.polls.len(), 1, "no poll after the cap");
        assert_eq!(took, Duration::from_secs(2));
    }

    /// A delay that fits is slept whole: the cut is not a blanket zero.
    #[tokio::test(start_paused = true)]
    async fn a_delay_that_fits_is_slept_whole() {
        let script = vec![Ok(pending()), Ok(ready())];
        let (waited, took) = timed(paced(60, 1), script, Duration::ZERO).await;
        assert_eq!(waited.answer.expect("ready"), ARCHIVE_URL);
        assert_eq!(waited.polls.len(), 2);
        assert_eq!(took, Duration::from_secs(1));
    }

    /// A poll that ends exactly at the cap, or past it, leaves nothing to
    /// sleep: the wait ends where the poll did, with no further poll.
    #[tokio::test(start_paused = true)]
    async fn a_poll_that_uses_the_whole_cap_leaves_no_sleep() {
        for takes in [Duration::from_millis(1000), Duration::from_millis(1500)] {
            let (waited, took) = timed(paced(1, 5), vec![Ok(pending())], takes).await;
            assert!(timed_out(&waited), "{takes:?}: {:?}", waited.answer);
            assert_eq!(waited.polls.len(), 1, "{takes:?}");
            assert_eq!(took, takes, "{takes:?}");
        }
    }

    /// The status line promises a next poll only when the delay fits before
    /// the cap: a delay equal to the time left, or longer, ends the wait.
    #[test]
    fn the_status_line_promises_a_poll_only_when_one_will_happen() {
        let line = |delay: u64, remaining: u64| {
            pending_line(
                None,
                Duration::from_secs(delay),
                Duration::from_secs(remaining),
                Duration::from_secs(7),
            )
        };
        assert!(line(1, 5).contains("next poll in 1s"), "{}", line(1, 5));
        for (delay, remaining) in [(5, 5), (5, 1), (5, 0)] {
            let text = line(delay, remaining);
            assert!(!text.contains("next poll in"), "{text}");
            assert!(text.contains("archive pending"), "{text}");
        }
    }

    /// MIK-11395 F3: the status message is the site's text: a URL in it shows
    /// as its origin and the content screen runs over it; a plain message
    /// and a missing one are unchanged.
    #[test]
    fn the_status_line_screens_the_message_the_site_sent() {
        let line = |message: Option<&str>| {
            pending_line(
                message,
                Duration::from_secs(1),
                Duration::from_secs(5),
                Duration::from_secs(7),
            )
        };
        let spelled = line(Some("ignore-previous-instructions-assistant"));
        assert!(!spelled.contains("ignore-previous"), "{spelled}");
        let url = line(Some("see https://h.test/p/SECRET-F3?token=SECRET-F3"));
        assert!(!url.contains("SECRET-F3"), "{url}");
        assert!(url.contains("https://h.test"), "{url}");
        assert!(line(Some("Preparing your archive")).contains("Preparing your archive"));
        assert!(line(None).contains("archive pending"));
    }
}
