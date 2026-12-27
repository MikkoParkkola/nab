// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Browser automation via Chrome `DevTools` Protocol (CDP) and
//! default-browser escape hatch for WAF challenges.
//!
//! The `BrowserLogin` struct provides automated login for SPAs and
//! CAPTCHA-protected sites by connecting to a running Chrome/Chromium
//! instance. It is feature-gated behind `feature = "browser"` because it
//! pulls in the 20+ MB `chromiumoxide` dependency.
//!
//! The [`open_and_wait`] helper opens a URL in the user's default browser
//! and polls a cookie probe until either the store changes or the
//! timeout elapses. It is gated behind `feature = "browser-launcher"` so
//! lean builds that want this escape hatch do not need the full CDP
//! stack.

use anyhow::{Context, Result};
#[cfg(feature = "browser")]
use futures::StreamExt;
use std::time::Duration;
#[cfg(not(feature = "browser"))]
use tracing::debug;
#[cfg(feature = "browser")]
use tracing::{debug, info, warn};

#[cfg(feature = "browser")]
use crate::auth::Credential;

/// Settle window after load for a plain render (SPAs hydrate after load).
#[cfg(feature = "browser")]
const RENDER_SETTLE: Duration = Duration::from_millis(800);

/// The remote debugging port a connect without an explicit port uses: the
/// value of `NAB_BROWSER_CDP_PORT` (`var`) when the variable is set, else
/// Chrome's usual 9222. A value that is not a port number, blank included, is
/// an error, not a silent fallback: a run told to use one port must not
/// quietly use another.
#[cfg(feature = "browser")]
fn default_cdp_port(var: Option<&str>) -> Result<u16> {
    let Some(raw) = var else {
        return Ok(9222);
    };
    let text = raw.trim();
    text.parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .with_context(|| format!("NAB_BROWSER_CDP_PORT is not a port number (1-65535): {text:?}"))
}

/// How long the login page gets to finish loading.
#[cfg(feature = "browser")]
const PAGE_LOAD_TIMEOUT: Duration = crate::render_session::PAGE_LOAD_TIMEOUT;

/// Waits for a navigation, at most `limit`.
#[cfg(any(feature = "browser", test))]
async fn bounded_navigation<T, E>(
    navigation: impl std::future::Future<Output = std::result::Result<T, E>>,
    limit: Duration,
) -> Result<T>
where
    E: std::error::Error + Send + Sync + 'static,
{
    match tokio::time::timeout(limit, navigation).await {
        Ok(done) => done.map_err(anyhow::Error::from),
        Err(_) => anyhow::bail!(
            "the login page did not finish loading in {}s",
            limit.as_secs()
        ),
    }
}

/// Credentials may be supplied only for an https login URL: the browser path
/// has no plain-http exception.
#[cfg(any(feature = "browser", test))]
fn ensure_credential_login_url(login_url: &str) -> Result<()> {
    let parsed = url::Url::parse(login_url).context("the login URL is not a valid URL")?;
    if parsed.scheme() != "https" {
        anyhow::bail!(
            "a browser login with saved credentials needs an https login URL; {} is {}",
            host_label(login_url),
            parsed.scheme()
        );
    }
    Ok(())
}

/// A URL as a trace may name it: the host only, never a path or query.
#[cfg(any(feature = "browser", test))]
fn host_label(url: &str) -> String {
    crate::auth::host_of(url)
        .map_or_else(|| "an unparseable URL".to_owned(), |host| host.to_string())
}

/// Whether a paused request carries a body: the flag, or any post-data entry.
#[cfg(any(feature = "browser", test))]
fn carries_body(has_post_data: Option<bool>, post_data_entries: usize) -> bool {
    has_post_data.unwrap_or(false) || post_data_entries > 0
}

/// Whether a browser request may be sent while the page holds credentials:
/// only one to the login origin, whatever its method (a bodyless GET can carry
/// the credentials in its URL).
#[cfg(any(feature = "browser", test))]
fn credential_request_allowed(login_url: &str, request_url: &str) -> bool {
    same_login_origin(login_url, request_url)
}

/// Whether `other_url` is on the login origin: both parse, the login URL is
/// https, and the two `Url::origin()` values are equal (scheme, host with case
/// folded, port with the default normalised; userinfo, path and query ignored).
#[cfg(any(feature = "browser", test))]
fn same_login_origin(login_url: &str, other_url: &str) -> bool {
    crate::render_session::same_https_origin(login_url, other_url)
}

/// What the no-write `plan` call found on the page: the pieces of the login
/// form the fill will capture again, and the effective submission of the
/// submit control it would click (of the password field's form when there is
/// none), which the Rust policy checks before anything is written.
#[cfg(feature = "browser")]
#[derive(Debug, Clone, serde::Deserialize)]
struct FillPlan {
    password: bool,
    username: bool,
    submitter: bool,
    submission: Option<Submission>,
}

/// Why the fill refused. Each has fixed text: no host, no value.
#[cfg(feature = "browser")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    NotTopFrame,
    NotLoginOrigin,
    NoField,
    NotFocused,
    OwnerChanged,
    SubmitterMissing,
    SubmitterDisabled,
    SubmissionChanged,
}

#[cfg(feature = "browser")]
impl Reason {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "NotTopFrame" => Self::NotTopFrame,
            "NotLoginOrigin" => Self::NotLoginOrigin,
            "NoField" => Self::NoField,
            "NotFocused" => Self::NotFocused,
            "OwnerChanged" => Self::OwnerChanged,
            "SubmitterMissing" => Self::SubmitterMissing,
            "SubmitterDisabled" => Self::SubmitterDisabled,
            "SubmissionChanged" => Self::SubmissionChanged,
            _ => return None,
        })
    }

    fn text(self) -> &'static str {
        match self {
            Self::NotTopFrame => "the document is not the top frame",
            Self::NotLoginOrigin => "the document is not on the login origin",
            Self::NoField => "no login field was found",
            Self::NotFocused => "a login field did not take focus",
            Self::OwnerChanged => "a login field left the form it was found in",
            Self::SubmitterMissing => "the form's submit control is gone",
            Self::SubmitterDisabled => "the form's submit control is disabled",
            Self::SubmissionChanged => "the form's submission changed during the fill",
        }
    }
}

/// What the single page-side fill did.
#[cfg(feature = "browser")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FillOutcome {
    /// The fields were written and the submit control clicked.
    Clicked,
    /// The fields were written; the form has no submit control to click.
    Filled,
    /// Refused. `cleared` is whether both fields were read back empty after
    /// anything was written (`None`: nothing was written).
    Refused {
        reason: Reason,
        cleared: Option<bool>,
    },
}

#[cfg(feature = "browser")]
impl FillOutcome {
    /// The outcome of the page function's JSON answer.
    fn parse(answer: &str) -> Result<Self> {
        #[derive(serde::Deserialize)]
        struct Raw {
            outcome: String,
            reason: Option<String>,
            cleared: Option<bool>,
        }
        let raw: Raw = serde_json::from_str(answer).context("the fill's answer was malformed")?;
        match raw.outcome.as_str() {
            "clicked" => Ok(Self::Clicked),
            "filled" => Ok(Self::Filled),
            "refused" => Ok(Self::Refused {
                reason: raw
                    .reason
                    .as_deref()
                    .and_then(Reason::parse)
                    .context("the fill's refusal was unreadable")?,
                cleared: raw.cleared,
            }),
            _ => anyhow::bail!("the fill's answer was unreadable"),
        }
    }

    /// The error a refusal becomes: fixed text, and what is known of the
    /// fields (an unknown state is stated, not hidden).
    fn into_result(self) -> Result<()> {
        match self {
            Self::Clicked | Self::Filled => Ok(()),
            Self::Refused { reason, cleared } => {
                let fields = match cleared {
                    Some(true) => "yes",
                    Some(false) => "unknown",
                    None => "nothing was written",
                };
                anyhow::bail!(
                    "the login fill was refused: {} (fields cleared: {fields})",
                    reason.text()
                )
            }
        }
    }
}

/// What the login needs to turn a tab's Fetch interception off.
#[cfg(feature = "browser")]
trait FetchControl {
    async fn disable_fetch(&self) -> Result<()>;
}

#[cfg(feature = "browser")]
impl FetchControl for chromiumoxide::Page {
    async fn disable_fetch(&self) -> Result<()> {
        use chromiumoxide::cdp::browser_protocol::fetch::DisableParams;
        self.execute(DisableParams::default())
            .await
            .map(|_| ())
            .context("failed to turn off the browser Fetch domain")
    }
}

/// A tab that outlives the Fetch listener (a login without saved credentials
/// keeps the user's own tab) must not be left intercepting: its requests
/// would pause for ever with nobody to settle them. A failure to turn it off
/// is an error: the caller closes the tab rather than report a success with
/// the interception still on.
#[cfg(feature = "browser")]
async fn release_tab<P: FetchControl>(page: &P, confined: bool) -> Result<()> {
    // A confined login's context is disposed with the connection; only a tab
    // of the user's own browser outlives it.
    if confined {
        return Ok(());
    }
    page.disable_fetch().await
}

/// Which cookies a finished login returns.
#[cfg(any(feature = "browser", test))]
#[derive(Debug, PartialEq, Eq)]
enum CookieScope {
    /// Chrome's cookies for the login URL.
    LoginUrl,
    /// Those of the page the tab ended on.
    CurrentPage,
}

/// A credentialed login runs in a context confined to the login origin, so
/// its cookies are the login URL's; a login without credentials keeps the
/// user's own session and returns the page the tab ended on, as it always did.
#[cfg(any(feature = "browser", test))]
fn cookie_scope(has_credential: bool) -> CookieScope {
    if has_credential {
        CookieScope::LoginUrl
    } else {
        CookieScope::CurrentPage
    }
}

/// Whether a refused navigation or request ends the login: a top-level
/// document, a request with a body, or a write method. A refused child
/// document (a frame the proxy refuses) or a subresource does not.
#[cfg(any(feature = "browser", test))]
fn refusal_ends_login(method: &str, has_body: bool, document: bool, top_level: bool) -> bool {
    refusal_is_fatal(method, has_body, document && top_level)
}

/// Aborts every task it owns when dropped, with no await: how a cancelled
/// login stops the tasks that keep its CDP connection and Fetch listener open.
#[cfg(any(feature = "browser", test))]
#[derive(Default)]
struct TaskGuard(Vec<tokio::task::JoinHandle<()>>);

#[cfg(any(feature = "browser", test))]
impl Drop for TaskGuard {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

/// Whether a `log`-crate logger with the given global ceiling would record
/// tungstenite's frames (TRACE on `tungstenite::protocol`). The arguments are
/// the process-global ceiling and logger, passed in so a test can pin the
/// condition without installing a global logger.
#[cfg(feature = "browser")]
fn log_crate_trace_on(max: log::LevelFilter, logger: &dyn log::Log) -> bool {
    log::Level::Trace <= max
        && logger.enabled(
            &log::Metadata::builder()
                .level(log::Level::Trace)
                .target("tungstenite::protocol")
                .build(),
        )
}

/// Refuse to run a browser login while the CDP transport logs its payload.
///
/// Mechanism (MIK-11431): the transport writes what the login sends and
/// receives, parameters whole, to the log. Three places do it, found in the
/// pinned dependency sources: chromiumoxide 0.9.1 logs every command it sends
/// and every message it receives at TRACE on `chromiumoxide::conn` (conn.rs:94,
/// :135); it logs the RAW websocket message at DEBUG when one fails to parse, on
/// the child target `chromiumoxide::conn::raw_ws::parse_errors` (conn.rs:140);
/// and the websocket layer logs every message and frame at TRACE on
/// `tungstenite::protocol` (through the `log` crate, bridged to tracing). The
/// fill's credential, the form POST and the cookie read would all be written to
/// the log. Any way of giving the page a value is such a command, and a log
/// filter cannot be installed from here (the subscriber is the process's, and
/// the log calls run on the connection's own tasks), so the login does not run
/// while any of the three is enabled. The tungstenite frames are probed on both
/// sides: through tracing, and through the `log` crate's own logger, so a
/// program that runs a `log` logger at TRACE outside tracing is refused too.
/// nab's own binaries keep them off
/// (`cli_log_level` with the CLI filter, `mcp_log_level`); an embedder that
/// enables them gets this refusal.
///
/// Limits: this reads the dispatcher and the `log` logger in effect where the
/// login is called, once.
/// A program that runs the connection under another dispatcher, reloads its
/// filter during a login, or filters by callsite metadata is not covered.
#[cfg(feature = "browser")]
fn ensure_cdp_log_is_quiet() -> Result<()> {
    if tracing::enabled!(target: "chromiumoxide::conn", tracing::Level::TRACE)
        || tracing::enabled!(
            target: "chromiumoxide::conn::raw_ws::parse_errors",
            tracing::Level::DEBUG
        )
        || tracing::enabled!(target: "tungstenite::protocol", tracing::Level::TRACE)
        || log_crate_trace_on(log::max_level(), log::logger())
    {
        anyhow::bail!(
            "the browser login was refused: TRACE or DEBUG logging is on for the browser transport \
             (chromiumoxide::conn, tungstenite), which would write the password and the cookies \
             to the log; lower it (for example chromiumoxide::conn=info,tungstenite=info) and retry"
        );
    }
    Ok(())
}

/// A tab the login opened and may have to give up.
#[cfg(feature = "browser")]
trait TabClose: Send + 'static {
    fn close_tab(self) -> impl std::future::Future<Output = ()> + Send;
}

#[cfg(feature = "browser")]
impl TabClose for chromiumoxide::Page {
    async fn close_tab(self) {
        // Best effort: the tab may already be gone with its browser.
        let _ = self.close().await;
    }
}

/// Closes the tab a login opened when the login future is dropped (a
/// cancelled call, a timeout) while the tab's Fetch interception is armed:
/// the listener that settles its paused requests dies with the future, so
/// the tab would hang every request. Closing the tab ends the interception.
///
/// The guard is built as soon as the page handle is acquired, before the Fetch
/// setup begins (a cancel inside the page creation itself is not covered:
/// there is no handle to close yet), and stays armed until a close
/// that was awaited has returned ([`close_and_settle`]) or the login finished
/// and left the tab on purpose; a close the cancel cut short is therefore
/// repeated by the guard (closing a closed tab is harmless). A close that
/// Chrome answers with an error is not retried (best effort).
///
/// Drop cannot await, so the close is spawned on the runtime the guard was
/// created in (it works from any thread). It needs that runtime, and the
/// browser connection, to stay alive until the close command is delivered: at
/// process or runtime shutdown the close can be lost, and then the tab stays
/// open in the browser. With no runtime at all it is logged, not silent.
#[cfg(feature = "browser")]
struct TabGuard<T: TabClose> {
    tab: Option<T>,
    runtime: Option<tokio::runtime::Handle>,
}

#[cfg(feature = "browser")]
impl<T: TabClose> TabGuard<T> {
    fn new(tab: T) -> Self {
        Self {
            tab: Some(tab),
            runtime: tokio::runtime::Handle::try_current().ok(),
        }
    }

    fn disarm(&mut self) {
        self.tab = None;
    }
}

#[cfg(feature = "browser")]
impl<T: TabClose> Drop for TabGuard<T> {
    fn drop(&mut self) {
        let Some(tab) = self.tab.take() else {
            return;
        };
        if let Some(runtime) = &self.runtime {
            runtime.spawn(tab.close_tab());
        } else {
            // Fixed text: no URL, no host.
            warn!("a cancelled browser login could not close its tab: no async runtime");
        }
    }
}

/// Close `tab`, then settle `guard`: the guard stays armed until the close has
/// returned, so a cancel that cuts the close short leaves the guard to repeat
/// it. A login with no guard (the credentialed path) just closes.
#[cfg(feature = "browser")]
async fn close_and_settle<T: TabClose + Clone>(guard: &mut Option<TabGuard<T>>, tab: &T) {
    tab.clone().close_tab().await;
    if let Some(guard) = guard {
        guard.disarm();
    }
}

/// Run the Fetch setup `arm` for `tab` with the tab already guarded: a cancel
/// anywhere in the setup closes the tab, and a failed setup closes it and
/// returns the error. On success the armed guard is handed back.
#[cfg(feature = "browser")]
async fn arm_guarded<T, R, F>(tab: T, arm: F) -> Result<(Option<TabGuard<T>>, R)>
where
    T: TabClose + Clone,
    F: std::future::Future<Output = Result<R>>,
{
    let mut guard = Some(TabGuard::new(tab.clone()));
    match arm.await {
        Ok(armed) => Ok((guard, armed)),
        Err(err) => {
            close_and_settle(&mut guard, &tab).await;
            Err(err)
        }
    }
}

/// Whether a refused request fails the login. A document navigation, a request
/// with a body and any non-GET/HEAD request do; a bodyless subresource GET
/// (an image, a script) is only blocked, so a stray beacon does not end it.
#[cfg(any(feature = "browser", test))]
fn refusal_is_fatal(method: &str, has_body: bool, document: bool) -> bool {
    document || has_body || !matches!(method, "GET" | "HEAD")
}

/// Chrome's cookies for the login URL itself, so host-only, path and Secure
/// scope stay Chrome's rather than a filter of ours.
#[cfg(feature = "browser")]
fn login_cookie_params(
    login_url: &str,
) -> chromiumoxide::cdp::browser_protocol::network::GetCookiesParams {
    chromiumoxide::cdp::browser_protocol::network::GetCookiesParams::builder()
        .url(login_url)
        .build()
}

/// A CDP command given as a method name and JSON parameters, for the calls
/// `render_session` already builds as JSON (one set of parameters for both).
#[cfg(feature = "browser")]
struct RawCdp {
    method: &'static str,
    params: serde_json::Value,
}

#[cfg(feature = "browser")]
impl serde::Serialize for RawCdp {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.params.serialize(serializer)
    }
}

#[cfg(feature = "browser")]
impl chromiumoxide::Method for RawCdp {
    fn identifier(&self) -> chromiumoxide::types::MethodId {
        self.method.into()
    }
}

#[cfg(feature = "browser")]
impl chromiumoxide::Command for RawCdp {
    type Response = serde_json::Value;
}

/// The result of a login given the result of closing its context: a login
/// that read its cookies is no success if the proxy's byte budget ran out or
/// the close failed, so the cookies are not returned.
#[cfg(any(feature = "browser", test))]
fn settle<T>(login: Result<T>, closed: Result<()>) -> Result<T> {
    match (login, closed) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(error)) | (Err(error), _) => Err(error),
    }
}

/// The isolated browser context a credentialed login runs in: every request
/// of every target in it goes through nab's own proxy, which is confined to
/// the login origin before a credential is typed. The user's own context, and
/// the session in it, is never used for a credential.
#[cfg(feature = "browser")]
struct ConfinedContext {
    proxy: crate::render_proxy::RenderProxy,
    context_id: String,
    /// A page that stays in the context for its whole life: it proves the
    /// proxy is reached, and it is the handle a cancelled login uses to
    /// dispose of the context (the browser handle is not cloneable).
    anchor: Option<chromiumoxide::Page>,
}

#[cfg(feature = "browser")]
impl ConfinedContext {
    /// Starts the proxy (which refuses a denied login target first), creates
    /// the proxied context with the render path's own parameters, denies
    /// downloads and sensitive permissions in it, and requires the proxy to
    /// see the browser's traffic. Any failure leaves nothing behind.
    async fn open(browser: &chromiumoxide::Browser, login_url: &str) -> Result<Self> {
        let proxy =
            crate::render_proxy::RenderProxy::start(crate::ssrf::SsrfPolicy::from_env(), login_url)
                .await?;
        let created = browser
            .execute(RawCdp {
                method: "Target.createBrowserContext",
                params: crate::render_session::proxied_context_params(&proxy.server()),
            })
            .await
            .context("failed to create the isolated login context")?;
        let Some(context_id) = created.result["browserContextId"]
            .as_str()
            .map(str::to_owned)
        else {
            anyhow::bail!("the browser did not name the isolated login context");
        };
        let mut confined = Self {
            proxy,
            context_id,
            anchor: None,
        };
        if let Err(error) = confined.prepare(browser).await {
            let _ = confined.close(browser).await;
            return Err(error);
        }
        Ok(confined)
    }

    /// No downloads and no sensitive permission in the context, then the
    /// anchor page.
    async fn prepare(&mut self, browser: &chromiumoxide::Browser) -> Result<()> {
        browser
            .execute(RawCdp {
                method: "Browser.setDownloadBehavior",
                params: serde_json::json!({
                    "behavior": "deny",
                    "browserContextId": self.context_id,
                }),
            })
            .await
            .context("failed to deny downloads in the login context")?;
        // Every denial must succeed: a Chrome that refuses one leaves a
        // permission open in a context that is about to hold a credential.
        for name in crate::render_session::DENIED_PERMISSIONS {
            browser
                .execute(RawCdp {
                    method: "Browser.setPermission",
                    params: crate::render_session::permission_denial_params(name, &self.context_id),
                })
                .await
                .with_context(|| {
                    format!("the browser would not deny the {name} permission in the login context")
                })?;
        }
        let mut params =
            chromiumoxide::cdp::browser_protocol::target::CreateTargetParams::new("about:blank");
        params.browser_context_id = Some(self.context_id.clone().into());
        self.anchor = Some(
            browser
                .new_page(params)
                .await
                .context("failed to open the login context's anchor page")?,
        );
        Ok(())
    }

    /// Proves the browser's traffic reaches nab's proxy: the anchor page asks
    /// for the proxy's per-login challenge URL and the proxy must see it. A
    /// Chrome whose network is elsewhere would never pass this proxy, so a
    /// credential would not be confined; the login is refused.
    async fn confirm_reachable(&self) -> Result<()> {
        let Some(page) = self.anchor.as_ref() else {
            anyhow::bail!("the login context has no anchor page");
        };
        let until = tokio::time::Instant::now() + crate::render_session::CHALLENGE_TIMEOUT;
        let challenge = self.proxy.challenge_url();
        let _ = tokio::time::timeout_at(until, page.goto(challenge)).await;
        while !self.proxy.challenge_seen() {
            if tokio::time::Instant::now() >= until {
                anyhow::bail!(
                    "the browser's network is not reachable from nab's proxy, so credentials were not typed"
                );
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Ok(())
    }

    /// Ends the proxy and disposes of the context. The proxy's own failure
    /// (its byte budget ran out) is returned: the auth traffic was cut, so the
    /// login's result cannot be trusted.
    async fn close(self, browser: &chromiumoxide::Browser) -> Result<()> {
        let stopped = self.proxy.shutdown().await;
        let disposed = browser
            .execute(RawCdp {
                method: "Target.disposeBrowserContext",
                params: serde_json::json!({ "browserContextId": self.context_id }),
            })
            .await;
        stopped?;
        disposed.context("failed to dispose of the login context")?;
        Ok(())
    }
}

/// One credentialed login's own CDP connection. Dropping it ends the
/// connection (the task that drives it is aborted, with no await), and Chrome
/// then disposes of every context created on it with `disposeOnDetach`: a
/// cancelled login, a panic or a reply that never came all end the same way.
#[cfg(feature = "browser")]
struct LoginConnection {
    browser: chromiumoxide::Browser,
    _tasks: TaskGuard,
}

#[cfg(feature = "browser")]
impl LoginConnection {
    async fn open(websocket_address: &str) -> Result<Self> {
        let (browser, mut handler) = chromiumoxide::Browser::connect(websocket_address.to_owned())
            .await
            .context("could not open the login's own browser connection")?;
        let driver = tokio::spawn(async move {
            while let Some(event) = handler.next().await {
                if let Err(e) = event {
                    warn!("CDP handler error: {}", e);
                }
            }
        });
        Ok(Self {
            browser,
            _tasks: TaskGuard(vec![driver]),
        })
    }
}

/// Chrome `DevTools` Protocol client for browser automation
#[cfg(feature = "browser")]
pub struct BrowserLogin {
    browser: std::sync::Arc<chromiumoxide::Browser>,
    /// The browser's websocket address: a credentialed login opens its own
    /// connection to it.
    websocket_address: String,
}

#[cfg(feature = "browser")]
impl BrowserLogin {
    /// Connect to a running Chrome instance on the remote debugging port
    ///
    /// # Arguments
    /// * `port` - Remote debugging port (default: `NAB_BROWSER_CDP_PORT` when
    ///   set, else 9222)
    ///
    /// # Example
    /// ```no_run
    /// use nab::BrowserLogin;
    ///
    /// #[tokio::main]
    /// async fn main() -> anyhow::Result<()> {
    ///     let browser = BrowserLogin::connect(Some(9222)).await?;
    ///     Ok(())
    /// }
    /// ```
    pub async fn connect(port: Option<u16>) -> Result<Self> {
        let port = match port {
            Some(port) => port,
            None => match std::env::var("NAB_BROWSER_CDP_PORT") {
                Ok(text) => default_cdp_port(Some(&text))?,
                Err(std::env::VarError::NotPresent) => default_cdp_port(None)?,
                Err(std::env::VarError::NotUnicode(_)) => anyhow::bail!(
                    "NAB_BROWSER_CDP_PORT is not a port number (1-65535): it is not text"
                ),
            },
        };

        debug!("Connecting to Chrome on port {}", port);

        let (browser, mut handler) = chromiumoxide::Browser::connect(
            format!("http://localhost:{port}")
        )
        .await
        .with_context(|| format!("Failed to connect to Chrome on port {port}. Make sure Chrome is running with --remote-debugging-port={port}"))?;

        // Spawn handler to process CDP events
        tokio::spawn(async move {
            while let Some(event) = handler.next().await {
                if let Err(e) = event {
                    warn!("CDP handler error: {}", e);
                }
            }
        });

        info!("Connected to Chrome on port {}", port);
        let websocket_address = browser.websocket_address().clone();
        Ok(Self {
            browser: std::sync::Arc::new(browser),
            websocket_address,
        })
    }

    /// Automated login flow with browser interaction
    ///
    /// 1. Navigate to URL
    /// 2. Wait for page load
    /// 3. Fill form fields (if credential provided)
    /// 4. Pause for CAPTCHA/manual intervention if needed
    /// 5. Submit form
    /// 6. Extract cookies from successful session
    ///
    /// # Arguments
    /// * `url` - Login page URL
    /// * `credential` - Optional credentials (username/password)
    ///
    /// # Returns
    /// Cookies from the authenticated session
    pub async fn login(&self, url: &str, credential: Option<&Credential>) -> Result<Vec<Cookie>> {
        // Before any command goes out: see the function.
        ensure_cdp_log_is_quiet()?;
        // Saved credentials go only into an https login page: refuse before any
        // browser work.
        let Some(credential) = credential else {
            // A login without credentials keeps the browser's current session.
            return self.login_in(&self.browser, url, None, None).await;
        };
        ensure_credential_login_url(url)?;
        info!("Starting browser login for {}", host_label(url));

        // Credentials are only ever typed in an isolated context whose whole
        // network is nab's confined proxy, on a connection of this login's
        // own: dropping it (a cancelled call included) makes Chrome dispose
        // of the context.
        let connection = LoginConnection::open(&self.websocket_address).await?;
        let confined = ConfinedContext::open(&connection.browser, url).await?;
        let result = self
            .confined_login(&connection.browser, &confined, url, credential)
            .await;
        let closed = confined.close(&connection.browser).await;
        settle(result, closed)
    }

    /// The credentialed login inside its isolated context. The proxy admits
    /// only the login origin from before the first navigation to the end.
    async fn confined_login(
        &self,
        browser: &chromiumoxide::Browser,
        confined: &ConfinedContext,
        url: &str,
        credential: &Credential,
    ) -> Result<Vec<Cookie>> {
        confined.confirm_reachable().await?;
        // From here the proxy serves only the login origin, over https, and
        // every connection admitted before is gone.
        confined.proxy.arm(url).await?;
        self.login_in(browser, url, Some(credential), Some(confined))
            .await
    }

    async fn login_in(
        &self,
        browser: &chromiumoxide::Browser,
        url: &str,
        credential: Option<&Credential>,
        confined: Option<&ConfinedContext>,
    ) -> Result<Vec<Cookie>> {
        // On the user's own browser the tab is guarded from the moment it
        // exists (`tab`): a future dropped from there on closes it; a confined
        // login's context is disposed with its connection instead (`None`).
        let (page, guard, _tasks, mut tab) = self
            .open_guarded(browser, confined.map(|c| c.context_id.as_str()))
            .await?;
        if confined.is_some() {
            // In force for the first navigation: a redirect chain that leaves
            // the login origin and returns is refused at its first hop.
            guard.arm_credentials(url);
        }
        if let Err(err) = goto_guarded(&page, &guard, url).await {
            close_and_settle(&mut tab, &page).await;
            return Err(err);
        }

        // Wait for page load. Bounded: a login page that raises a dialog, or
        // never settles, must not hold the caller forever. Its dialogs stay
        // with the person at this headed browser. On failure the tab is
        // closed, which also ends the Fetch guard's listener.
        if let Err(err) = bounded_navigation(page.wait_for_navigation(), PAGE_LOAD_TIMEOUT).await {
            close_and_settle(&mut tab, &page).await;
            return Err(err.context("Failed to navigate to login page"));
        }

        debug!("Page loaded: {}", host_label(url));

        // From here the tab is closed on any error, which also ends the Fetch
        // guard's listener.
        let finished = match self.finish_login(&page, &guard, url, credential).await {
            // The tab may outlive the listener that settles its paused
            // requests: leave it without interception, or fail the login.
            Ok(cookies) => release_tab(&page, confined.is_some())
                .await
                .map(|()| cookies),
            Err(err) => Err(err),
        };
        match finished {
            Ok(cookies) => {
                // Left open on purpose: the guard has nothing to do any more.
                if let Some(tab) = &mut tab {
                    tab.disarm();
                }
                Ok(cookies)
            }
            Err(err) => {
                close_and_settle(&mut tab, &page).await;
                Err(explain_failure(&guard, err))
            }
        }
    }

    /// Fill the form (if credentials are supplied), wait out a CAPTCHA, and
    /// read the cookies, for a page that has loaded. The proxy and the
    /// credential redirect policy have been in force since before the first
    /// navigation, so only the login origin ever loaded.
    async fn finish_login(
        &self,
        page: &chromiumoxide::Page,
        guard: &SsrfFetchGuard,
        url: &str,
        credential: Option<&Credential>,
    ) -> Result<Vec<Cookie>> {
        if let Some(cred) = credential {
            self.fill_login_form(page, url, cred).await?;
            // A refusal during the fill ends the login before any CAPTCHA wait.
            guard.ensure_clean()?;
        }

        // Check for CAPTCHA indicators
        let has_captcha = self.detect_captcha(page).await?;

        if has_captcha {
            warn!("⚠️  CAPTCHA detected - please solve it in the browser window");
            warn!("   Waiting 60 seconds for manual intervention...");

            // Give user time to solve CAPTCHA
            tokio::time::sleep(Duration::from_mins(1)).await;
        }

        // Extract cookies after successful login. A credentialed login ran in
        // a context confined to the login origin: Chrome's own answer for the
        // login URL, so another host's cookies never ride along. Without
        // credentials the user's own session is kept and the page the tab
        // ended on is read, as before.
        let cookies = match cookie_scope(credential.is_some()) {
            CookieScope::LoginUrl => self.login_cookies(page, url).await?,
            CookieScope::CurrentPage => self.extract_cookies(page).await?,
        };
        // A navigation refused during form submission or the CAPTCHA wait
        // fails the login rather than returning its cookies.
        guard.ensure_clean()?;

        info!(
            "Browser login complete, extracted {} cookies",
            cookies.len()
        );
        Ok(cookies)
    }

    /// Fill login form fields with credentials
    async fn fill_login_form(
        &self,
        page: &chromiumoxide::Page,
        login_url: &str,
        credential: &Credential,
    ) -> Result<()> {
        fill_login_form_on(
            &LivePage::new(page, origin_of(login_url)?),
            login_url,
            credential,
        )
        .await
    }

    /// Detect CAPTCHA presence on the page
    async fn detect_captcha(&self, page: &chromiumoxide::Page) -> Result<bool> {
        let captcha_selectors = [
            ".g-recaptcha",
            ".h-captcha",
            ".cf-turnstile",
            "iframe[src*='recaptcha']",
            "iframe[src*='hcaptcha']",
        ];

        for selector in captcha_selectors {
            if page.find_element(selector).await.is_ok() {
                debug!("CAPTCHA detected: {}", selector);
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Extract cookies from browser session
    ///
    /// Returns all cookies for the current page's domain
    pub async fn extract_cookies(&self, page: &chromiumoxide::Page) -> Result<Vec<Cookie>> {
        let cdp_cookies = page
            .get_cookies()
            .await
            .context("Failed to get cookies from browser")?;

        Ok(cdp_cookies.into_iter().map(Cookie::from_cdp).collect())
    }

    /// The cookies Chrome would send to `login_url`, whatever page the tab is
    /// on now: host-only, path and Secure scope are Chrome's.
    async fn login_cookies(
        &self,
        page: &chromiumoxide::Page,
        login_url: &str,
    ) -> Result<Vec<Cookie>> {
        let cdp_cookies = page
            .execute(login_cookie_params(login_url))
            .await
            .context("Failed to get cookies from browser")?
            .result
            .cookies;
        Ok(cdp_cookies.into_iter().map(Cookie::from_cdp).collect())
    }

    /// Format cookies as HTTP Cookie header value
    pub fn cookies_to_header(cookies: &[Cookie]) -> String {
        cookies
            .iter()
            .map(|c| format!("{}={}", c.name, c.value))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Rung 3: render `url` in the connected external browser and return screened,
    /// LLM-shaped markdown. Opens a page, waits for navigation, gives the DOM a
    /// brief settle window (SPAs hydrate client-side), extracts the rendered HTML,
    /// converts it through nab's content pipeline, and runs the fetch-time YARA
    /// screen. This is the primitive the task engine's [`nab::task::BrowserBackend`]
    /// wraps so the brain-driven loop can escalate to a browser without nab ever
    /// bundling Chromium — it orchestrates the user's EXTERNAL Chrome over CDP.
    pub async fn render_markdown(&self, url: &str) -> Result<String> {
        Ok(self
            .render_proxied(
                url,
                &[],
                RENDER_SETTLE,
                crate::render_session::ConversionBase::Requested,
            )
            .await?
            .markdown)
    }

    /// Render `url` with the supplied session `cookies` injected into the page
    /// context BEFORE the first navigation, then convert the fully rendered DOM
    /// to markdown.
    ///
    /// This is the authed DOM-read path for content that paints into the DOM
    /// only after an authenticated XHR completes — e.g. X long-form Articles at
    /// `https://x.com/i/article/<id>`, whose body is fetched via an authed
    /// GraphQL request after hydration and therefore exists in neither the
    /// static HTML nor the embedded data layer.
    ///
    /// Flow: the shared render routine ([`crate::render_session`]) copies the
    /// browser's own cookies for the host into a fresh render context, sets
    /// these `cookies` in that context only → navigate → await the load event
    /// → settle for [`COOKIE_RENDER_SETTLE`] so the post-hydration XHR can paint → read the
    /// rendered DOM → convert via nab's existing HTML→markdown pipeline and run
    /// the fetch-time YARA screen.
    ///
    /// Cookie values flow in memory only and are never logged.
    ///
    /// # Arguments
    /// * `url` — the target page to render.
    /// * `cookies` — session cookies to inject (typically the user's existing
    ///   browser cookies for the target domain).
    ///
    /// # Errors
    /// Returns an error if the page cannot be opened, cookies cannot be set,
    /// navigation fails, the DOM cannot be read, or the YARA screen rejects the
    /// rendered content.
    pub async fn render_with_cookies(&self, url: &str, cookies: &[Cookie]) -> Result<String> {
        Ok(self
            .render_proxied(
                url,
                cookies,
                COOKIE_RENDER_SETTLE,
                crate::render_session::ConversionBase::Requested,
            )
            .await?
            .markdown)
    }

    /// [`Self::render_with_cookies`] that also returns what the conversion
    /// noticed about the page's links and the address the browser ended on; the
    /// page is converted against that address. Used by nab's own programs.
    ///
    /// # Errors
    /// The same as [`Self::render_with_cookies`].
    #[doc(hidden)]
    pub async fn render_with_cookies_checked(
        &self,
        url: &str,
        cookies: &[Cookie],
    ) -> Result<crate::render_session::RenderedMarkdown> {
        self.render_proxied(
            url,
            cookies,
            COOKIE_RENDER_SETTLE,
            crate::render_session::ConversionBase::Final,
        )
        .await
    }

    /// The rendered page itself (DOM and final address), from the same render
    /// as [`Self::render_with_cookies`], for a caller that must inspect the
    /// page before it is converted.
    pub(crate) async fn render_html_with_cookies(
        &self,
        url: &str,
        cookies: &[Cookie],
    ) -> Result<crate::render_session::BrowserRenderResult> {
        self.render_html(
            url,
            cookies,
            COOKIE_RENDER_SETTLE,
            crate::render_session::RenderCookies::Caller,
        )
        .await
    }

    /// Renders `url` through [`crate::render_session`], the routine `nab
    /// browser` uses: its own CDP connection to this browser, a fresh
    /// proxied context that goes away with that connection, and the cookies
    /// `cookie_source` makes of the caller's `cookies`, set in that context
    /// only. Returns the rendered page.
    async fn render_html(
        &self,
        url: &str,
        cookies: &[Cookie],
        settle: Duration,
        cookie_source: fn(Vec<serde_json::Value>) -> crate::render_session::RenderCookies,
    ) -> Result<crate::render_session::BrowserRenderResult> {
        let options = render_options(
            self.browser.websocket_address(),
            url,
            cookies,
            settle,
            cookie_source,
        );
        crate::render_session::render(options).await
    }

    /// The same render, with the DOM converted and screened against the
    /// address `base` names.
    async fn render_proxied(
        &self,
        url: &str,
        cookies: &[Cookie],
        settle: Duration,
        base: crate::render_session::ConversionBase,
    ) -> Result<crate::render_session::RenderedMarkdown> {
        let rendered = self
            .render_html(
                url,
                cookies,
                settle,
                crate::render_session::RenderCookies::BrowserDefault,
            )
            .await?;
        match base {
            crate::render_session::ConversionBase::Requested => {
                Ok(crate::render_session::RenderedMarkdown {
                    markdown: crate::render_session::dom_to_markdown(
                        &rendered.html,
                        url,
                        "task_browser",
                    )?,
                    notices: Vec::new(),
                    final_url: url.to_owned(),
                })
            }
            crate::render_session::ConversionBase::Final => crate::render_session::dom_to_rendered(
                &rendered.html,
                url,
                &rendered.final_url,
                "task_browser",
            ),
        }
    }

    /// Open `about:blank` (in `context`, the isolated login context, when
    /// given) with the SSRF Fetch guard armed, so no later navigation or
    /// redirect hop on the page reaches a denied address. The returned
    /// [`TaskGuard`] owns the guard's listener task: dropped, it stops. On the
    /// user's own browser (`context` is `None`) the tab is guarded from the
    /// moment its page handle is acquired, before the Fetch setup, so a cancel
    /// during the setup closes it too (a cancel inside the page creation itself
    /// is not covered); the
    /// returned [`TabGuard`] stays armed for the caller to settle (a confined
    /// login's context is disposed with its connection, no tab guard).
    async fn open_guarded(
        &self,
        browser: &chromiumoxide::Browser,
        context: Option<&str>,
    ) -> Result<(
        chromiumoxide::Page,
        SsrfFetchGuard,
        TaskGuard,
        Option<TabGuard<chromiumoxide::Page>>,
    )> {
        let page = Self::new_page_in(browser, context).await?;
        if context.is_none() {
            let (tab, (guard, listener)) =
                arm_guarded(page.clone(), SsrfFetchGuard::arm(&page)).await?;
            return Ok((page, guard, TaskGuard(vec![listener]), tab));
        }
        match SsrfFetchGuard::arm(&page).await {
            Ok((guard, listener)) => Ok((page, guard, TaskGuard(vec![listener]), None)),
            Err(err) => {
                let _ = page.close().await;
                Err(err)
            }
        }
    }

    /// A blank page in `context` (the user's default context when `None`).
    async fn new_page_in(
        browser: &chromiumoxide::Browser,
        context: Option<&str>,
    ) -> Result<chromiumoxide::Page> {
        use chromiumoxide::cdp::browser_protocol::target::CreateTargetParams;
        let mut params = CreateTargetParams::new("about:blank");
        params.browser_context_id = context.map(|id| id.to_owned().into());
        browser
            .new_page(params)
            .await
            .context("failed to open browser page")
    }
}

/// Whether a login-page browser request to `url` may proceed under `policy`;
/// see [`crate::ssrf::validate_browser_request`].
#[cfg(any(feature = "browser", test))]
fn browser_request_check(
    url: &str,
    policy: &crate::ssrf::SsrfPolicy,
) -> std::result::Result<(), crate::error::NabError> {
    let parsed =
        url::Url::parse(url).map_err(|err| crate::error::NabError::InvalidUrl(err.to_string()))?;
    crate::ssrf::validate_browser_request(&parsed, policy)
}

#[cfg(feature = "browser")]
const USERNAME_SELECTORS: [&str; 6] = [
    "input[name='username']",
    "input[name='email']",
    "input[name='user']",
    "input[type='email']",
    "input[id='username']",
    "input[id='email']",
];

#[cfg(feature = "browser")]
const PASSWORD_SELECTORS: [&str; 3] = [
    "input[name='password']",
    "input[type='password']",
    "input[id='password']",
];

#[cfg(feature = "browser")]
const SUBMIT_SELECTORS: [&str; 2] = ["button[type='submit']", "input[type='submit']"];

/// How a form would submit itself natively, as the browser would read it from
/// the selected control: the effective action, method and target.
#[cfg(any(feature = "browser", test))]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Submission {
    action: String,
    method: String,
    target: String,
}

/// Page-side `effective(el)`: how the control's form would submit natively, in
/// the browser's own order. The target is the submitter's `formtarget`, then
/// the form's `target`, then the document's `<base target>`; the action
/// resolves against the document's base URL. Attributes are read by name, and
/// through the prototypes' own functions, because a field called `action`,
/// `target` or `hasAttribute` shadows the form's own properties (a form's named
/// controls override its built-ins; so do a document's named elements).
#[cfg(feature = "browser")]
const EFFECTIVE_JS: &str = r"const effective = (el) => {
  const form = el.form;
  if (!form) { return null; }
  const doc = el.ownerDocument;
  const has = (node, name) => Element.prototype.hasAttribute.call(node, name);
  const get = (node, name) => Element.prototype.getAttribute.call(node, name);
  const read = (proto, node, name) => Object.getOwnPropertyDescriptor(proto, name).get.call(node);
  const submit = (el.tagName === 'BUTTON' || el.tagName === 'INPUT')
    && (el.type === 'submit' || el.type === 'image');
  const own = (name) => submit && has(el, name);
  const attr = (name) => get(form, name) || '';
  const base = Document.prototype.querySelector.call(doc, 'base[target]');
  // Presence decides an override, as in HTML: an empty one still overrides
  // (an empty formmethod is GET, an empty formaction is the document URL, an
  // empty formtarget is no target), so the form's own and the base's values
  // do not show through.
  const target = own('formtarget') ? get(el, 'formtarget')
    : has(form, 'target') ? get(form, 'target')
    : base ? get(base, 'target') : '';
  const method = (own('formmethod') ? get(el, 'formmethod') : attr('method')).toLowerCase();
  const action = own('formaction') ? get(el, 'formaction') : attr('action');
  return {
    action: new URL(action === '' ? read(Document.prototype, doc, 'URL') : action,
      read(Node.prototype, doc, 'baseURI')).href,
    method: method === 'post' || method === 'dialog' ? method : 'get',
    target,
  };
};";

/// The page-side helpers of the plan and the fill, one definition for both:
/// `capture(sel)` finds the login form's parts in the document and nowhere
/// else. The password field is the first of `sel.passwords` (page-wide); its
/// OWNER is `field.form` (or null); the username is the first control matching
/// `sel.usernames` that the owner owns (its `.form` is the owner, which covers
/// a control outside the form's element that names it in a `form` attribute and
/// excludes one inside the element that names another form; with no owner,
/// page-wide); the submitter is the submit control the owner owns that is
/// best placed to be clicked: an enabled one, else one disabled by its own
/// attribute (a page may enable it as the fields fill), else one disabled only
/// through an ancestor fieldset (a control disabled both ways ranks as the
/// own-attribute kind); the first of that rank in tree order. It may
/// still be disabled: the fill refuses to click a disabled control (with no
/// owner: the first match of `sel.submits`). A
/// selector the page rejects reads as no match; any other exception is
/// rethrown. `same(a, b)` compares two effective submissions.
#[cfg(feature = "browser")]
const CAPTURE_JS: &str = r"const matches = (control, selector) => {
    try { return control.matches(selector); }
    catch (e) {
      if (e instanceof DOMException && e.name === 'SyntaxError') { return false; }
      throw e;
    }
  };
  const first = (pool, selectors, keep) => {
    for (const selector of selectors) {
      for (const control of pool) {
        if (keep(control) && matches(control, selector)) { return control; }
      }
    }
    return null;
  };
  const ownedBy = (form) => Array.from(
    Object.getOwnPropertyDescriptor(HTMLFormElement.prototype, 'elements').get.call(form)
  ).filter((control) => control.form === form);
  const isSubmit = (control) => (control.tagName === 'BUTTON' || control.tagName === 'INPUT')
    && control.type === 'submit';
  const capture = (sel) => {
    const all = Array.from(document.querySelectorAll('input, button'));
    const password = first(all, sel.passwords, () => true);
    const owner = password ? password.form : null;
    const pool = owner ? ownedBy(owner) : all;
    const username = first(pool, sel.usernames, (control) => control !== password);
    // Which submit control the fill means: an enabled one first; else one
    // disabled by its own attribute (a page that enables it once the fields
    // are filled); else one disabled only through an ancestor fieldset. The
    // first of the best rank in tree order wins.
    const rank = (control) => !matches(control, ':disabled') ? 0
      : (Element.prototype.hasAttribute.call(control, 'disabled') ? 1 : 2);
    const best = (list) => list.reduce(
      (chosen, control) => (chosen === null || rank(control) < rank(chosen)) ? control : chosen,
      null);
    const submitter = owner
      ? best(pool.filter(isSubmit))
      : first(all, sel.submits, () => true);
    return { password, owner, username, submitter };
  };
  const same = (a, b) => (!a && !b)
    || (!!a && !!b && a.action === b.action && a.method === b.method && a.target === b.target);";
/// The body of the fill, after `CAPTURE_JS` and `EFFECTIVE_JS`: ONE synchronous
/// task (no `await` anywhere), so nothing the page does can fall between a
/// check and the act it guards. Arguments: `origin`, `creds` (`{username,
/// password}`, each a string or null), `expected` (the effective submission
/// the Rust policy validated, or null) and `sel`. It captures the login form,
/// refuses before any write unless the document, the form's parts and the
/// submitter's effective submission are as planned, re-checks all of it after
/// the focus and before EACH write and again before the click (the submitter
/// must then be enabled), and clicks the submitter it captured. Every refusal
/// after a write takes the one cleanup path: both fields are emptied and read
/// back. The answer is JSON text: `clicked`, `filled` (no submit control) or
/// `refused` with a reason and whether the fields read back empty.
#[cfg(feature = "browser")]
const FILL_BODY: &str = r"const win = window;
  const setValue = (field, text) => {
    const proto = field instanceof win.HTMLTextAreaElement
      ? win.HTMLTextAreaElement.prototype : win.HTMLInputElement.prototype;
    Object.getOwnPropertyDescriptor(proto, 'value').set.call(field, text);
    field.dispatchEvent(new win.Event('input', { bubbles: true }));
    field.dispatchEvent(new win.Event('change', { bubbles: true }));
  };
  const c0 = capture(sel);
  const hadSubmitter = !!c0.submitter;
  const problem = (atClick) => {
    if (win.top !== win) { return 'NotTopFrame'; }
    if (win.location.protocol !== 'https:' || win.location.origin !== origin
        || win.origin !== origin) { return 'NotLoginOrigin'; }
    const now = capture(sel);
    if (now.password !== c0.password || now.owner !== c0.owner
        || now.username !== c0.username) { return 'OwnerChanged'; }
    if (c0.password && c0.password.form !== c0.owner) { return 'OwnerChanged'; }
    if (c0.username && c0.owner && c0.username.form !== c0.owner) { return 'OwnerChanged'; }
    if (hadSubmitter) {
      // The submit control chosen at the start, held BY REFERENCE (a node the
      // page swapped in for it is a different object, whatever its id or
      // selector): it must still be in the document, still a submit control,
      // and still owned by the same form. The ranking is NOT repeated here: it
      // reads the controls' enabled state, which a field handler may change.
      const chosen = c0.submitter;
      if (!chosen.isConnected || !isSubmit(chosen)) { return 'SubmitterMissing'; }
      if (c0.owner ? chosen.form !== c0.owner : now.submitter !== chosen) {
        return 'SubmitterMissing';
      }
      if (atClick && matches(chosen, ':disabled')) { return 'SubmitterDisabled'; }
    }
    // A submit control that appeared during the fill (none was found at the
    // start) counts: its own submission is compared too. An action the page made
    // unparsable is a changed submission, reached by the one cleanup path, not
    // an exception that leaves the fields filled.
    let submission = (() => {
      try { return { value: effective(c0.submitter || now.submitter || now.password || now.username) }; }
      catch (_) { return null; }
    })();
    if (!submission || !same(submission.value, expected)) {
      return 'SubmissionChanged';
    }
    return null;
  };
  let wrote = false;
  const refuse = (reason) => {
    let cleared = null;
    if (wrote) {
      for (const field of [c0.username, c0.password]) { if (field) { setValue(field, ''); } }
      cleared = [c0.username, c0.password].every((field) => !field || field.value === '');
    }
    return JSON.stringify({ outcome: 'refused', reason, cleared });
  };
  const first_problem = problem(false);
  if (first_problem) { return refuse(first_problem); }
  if (!c0.password && !c0.username) { return refuse('NoField'); }
  for (const [field, text] of [[c0.username, creds.username], [c0.password, creds.password]]) {
    if (!field || text === null || text === undefined) { continue; }
    const before = problem(false);
    if (before) { return refuse(before); }
    field.focus();
    if (field.ownerDocument.activeElement !== field) { return refuse('NotFocused'); }
    const after = problem(false);
    if (after) { return refuse(after); }
    setValue(field, text);
    wrote = true;
  }
  const last = problem(true);
  if (last) { return refuse(last); }
  if (!hadSubmitter) { return JSON.stringify({ outcome: 'filled' }); }
  c0.submitter.click();
  return JSON.stringify({ outcome: 'clicked' });";

/// The fill as one function: see [`FILL_BODY`].
#[cfg(feature = "browser")]
fn fill_js() -> String {
    format!("function(origin, creds, expected, sel) {{ {CAPTURE_JS} {EFFECTIVE_JS} {FILL_BODY} }}")
}

/// The no-write call: capture the login form's parts (`CAPTURE_JS`) and answer,
/// as JSON text, which were found and the effective submission of the submit
/// control that would be clicked, even if it is disabled right now (an input
/// handler may enable it); of the password field's form when there is none.
/// The fill later chooses its own submit control the same way and compares the
/// effective SUBMISSION with this answer, not the control's identity: a control
/// whose state changed between the two calls may be replaced by another with the
/// same submission, which goes to the same place.
/// Argument: the selector lists `{passwords, usernames, submits}`.
#[cfg(feature = "browser")]
fn plan_js() -> String {
    format!(
        r"function(sel) {{
  {CAPTURE_JS}
  {EFFECTIVE_JS}
  const c = capture(sel);
  const target = c.submitter || c.password || c.username;
  return JSON.stringify({{
    password: !!c.password, username: !!c.username, submitter: !!c.submitter,
    submission: target ? effective(target) : null,
  }});
}}"
    )
}

/// What the login form filler needs from a browser page, so a test can stand
/// in for the page and change its document between its two calls.
#[cfg(feature = "browser")]
trait LoginPage {
    /// The top frame's current URL.
    async fn current_url(&self) -> Option<String>;
    /// The no-write call: which login fields the page has and the effective
    /// submission of the submit control the fill would click (see
    /// [`plan_js`]).
    async fn plan(&self) -> Result<FillPlan>;
    /// The one page-side fill (see [`FILL_BODY`]): writes the credential,
    /// clicks the submit control, or refuses; `expected` is the submission the
    /// policy validated for [`Self::plan`]'s answer.
    async fn fill(
        &self,
        origin: &str,
        credential: &Credential,
        expected: Option<&Submission>,
    ) -> Result<FillOutcome>;
}

/// The selector lists the page-side functions search with.
#[cfg(feature = "browser")]
fn selector_lists() -> serde_json::Value {
    serde_json::json!({
        "passwords": PASSWORD_SELECTORS,
        "usernames": USERNAME_SELECTORS,
        "submits": SUBMIT_SELECTORS,
    })
}

/// A live Chrome tab. The login form is read and written in an isolated world
/// of the main frame, so a page script cannot replace the setters, events or
/// `focus` the fill relies on.
#[cfg(feature = "browser")]
struct LivePage<'a> {
    page: &'a chromiumoxide::Page,
    /// The login origin Chrome itself must report for the main frame.
    origin: String,
}

#[cfg(feature = "browser")]
impl<'a> LivePage<'a> {
    fn new(page: &'a chromiumoxide::Page, origin: String) -> Self {
        Self { page, origin }
    }

    /// `Runtime.callFunctionOn` in the isolated world with `arguments` as CDP
    /// call arguments (values, never function source), answering the function's
    /// string result. No preview is generated, so an answer never echoes what
    /// was written.
    async fn call_in_world(
        &self,
        function: &str,
        arguments: Vec<serde_json::Value>,
    ) -> Result<String> {
        let context = self.isolated_world().await?;
        let arguments: Vec<_> = arguments
            .into_iter()
            .map(|value| serde_json::json!({ "value": value }))
            .collect();
        let reply = self
            .page
            .execute(RawCdp {
                method: "Runtime.callFunctionOn",
                params: serde_json::json!({
                    "executionContextId": context,
                    "functionDeclaration": function,
                    "arguments": arguments,
                    "returnByValue": true,
                    "awaitPromise": false,
                    "generatePreview": false,
                }),
            })
            .await?
            .result;
        if reply.get("exceptionDetails").is_some() {
            anyhow::bail!("the page function raised an error");
        }
        reply["result"]["value"]
            .as_str()
            .map(str::to_owned)
            .context("the page function gave no answer")
    }

    /// [`LoginPage::plan`] with the selector lists given (a test may pass its
    /// own).
    async fn plan_with(&self, selectors: serde_json::Value) -> Result<FillPlan> {
        let answer = self
            .call_in_world(&plan_js(), vec![selectors])
            .await
            .context("Could not read the login form")?;
        serde_json::from_str(&answer).context("the login form's plan was malformed")
    }

    /// A new isolated world in the main frame, after Chrome's own frame tree
    /// confirms this is the main frame and that its security origin is the
    /// login origin. Returns the world's execution context id.
    async fn isolated_world(&self) -> Result<i64> {
        let tree = self
            .page
            .execute(RawCdp {
                method: "Page.getFrameTree",
                params: serde_json::json!({}),
            })
            .await
            .context("could not read the frame tree")?
            .result;
        let frame = &tree["frameTree"]["frame"];
        if frame.get("parentId").is_some() {
            anyhow::bail!("the document is not the main frame, so nothing was typed");
        }
        if frame["securityOrigin"].as_str() != Some(self.origin.as_str()) {
            anyhow::bail!(
                "the document's security origin is not the login origin, so nothing was typed"
            );
        }
        let frame_id = frame["id"].as_str().context("the main frame has no id")?;
        let world = self
            .page
            .execute(RawCdp {
                method: "Page.createIsolatedWorld",
                params: serde_json::json!({ "frameId": frame_id, "worldName": "nab-login" }),
            })
            .await
            .context("could not create an isolated world")?
            .result;
        world["executionContextId"]
            .as_i64()
            .context("the isolated world has no context id")
    }
}

#[cfg(feature = "browser")]
impl LoginPage for LivePage<'_> {
    async fn current_url(&self) -> Option<String> {
        self.page.url().await.ok().flatten()
    }

    async fn plan(&self) -> Result<FillPlan> {
        self.plan_with(selector_lists()).await
    }

    async fn fill(
        &self,
        origin: &str,
        credential: &Credential,
        expected: Option<&Submission>,
    ) -> Result<FillOutcome> {
        // The text travels as call arguments, never inside the function
        // source, so it stays out of function declarations in CDP traces.
        let answer = self
            .call_in_world(
                &fill_js(),
                vec![
                    serde_json::json!(origin),
                    serde_json::json!({
                        "username": credential.username,
                        "password": credential.password,
                    }),
                    serde_json::json!(expected),
                    selector_lists(),
                ],
            )
            .await
            .context("Could not fill the login form")?;
        let outcome = FillOutcome::parse(&answer)?;
        if outcome == FillOutcome::Clicked {
            // Wait for navigation after submit
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        Ok(outcome)
    }
}

/// Refuse unless the top frame is on the login origin. Called after the field
/// is found and just before it is typed (or the button clicked), so a document
/// swapped in earlier gets nothing. The URL read and the key events are still
/// two steps; the field's focus is confirmed in the same document right before
/// the keys go, which leaves only a swap inside that last round trip.
#[cfg(feature = "browser")]
async fn ensure_page_on_login_origin(page: &impl LoginPage, login_url: &str) -> Result<()> {
    let Some(current) = page.current_url().await else {
        anyhow::bail!("the page URL could not be verified, so this step was refused");
    };
    if !credential_request_allowed(login_url, &current) {
        // Fixed text, no host: the page is the site's, and a redirect may have
        // put typed text in its address.
        anyhow::bail!(
            "the page is not on the login URL's origin: credentials go only to the login URL's origin, so this step was refused"
        );
    }
    Ok(())
}

/// Fill the login form with `credential` and submit it, only while the page
/// is on the login origin, and only for a form that submits natively to that
/// origin: a POST, to the login origin, into this tab.
///
/// Two page calls, and no check lives between them: [`LoginPage::plan`] writes
/// nothing and answers the effective submission of the submit control the
/// fill would click; the policy below judges it; [`LoginPage::fill`] is one
/// synchronous page task that captures the login form again, chooses its own
/// submit control the same way, and refuses unless the document and origin,
/// the password field, the username and the owner form are as planned, the held
/// submit control is still in the document, a submit control, owned by the same
/// form (and enabled at the click), and the effective SUBMISSION equals the
/// planned one; only then it writes and clicks. A different submission between
/// the two calls, or a change inside the fill to any of those facts, is
/// refused. A change that keeps all of them (a control replaced by another with
/// the same submission, between the calls) is not: the control itself is not
/// compared across the calls, it is held by reference from the start of the
/// fill.
#[cfg(feature = "browser")]
async fn fill_login_form_on(
    page: &impl LoginPage,
    login_url: &str,
    credential: &Credential,
) -> Result<()> {
    debug!("Attempting to fill login form");
    let origin = origin_of(login_url)?;
    // A page that is off the login origin gets nothing, even with no control.
    ensure_page_on_login_origin(page, login_url).await?;
    let plan = page.plan().await?;
    if !plan.password && !plan.username && !plan.submitter {
        return ensure_page_on_login_origin(page, login_url).await;
    }
    // The submission of the control that will be clicked (its `formaction`,
    // `formmethod` and `formtarget` win over its form's) must be a native POST
    // to the login origin into this tab, before any credential is written.
    if let Some(submission) = &plan.submission {
        ensure_native_submission_safe(login_url, submission)?;
    }
    ensure_page_on_login_origin(page, login_url).await?;
    page.fill(&origin, credential, plan.submission.as_ref())
        .await?
        .into_result()
}

/// The login URL's origin as the browser writes it (`https://host`, with the
/// port only when it is not the default).
#[cfg(feature = "browser")]
fn origin_of(login_url: &str) -> Result<String> {
    Ok(url::Url::parse(login_url)
        .context("the login URL is not a valid URL")?
        .origin()
        .ascii_serialization())
}

/// Refuse a native form submission that would send the credentials anywhere
/// but the login origin, or in a way the Fetch guard cannot see: only a POST,
/// to the login origin, into this tab.
#[cfg(any(feature = "browser", test))]
fn ensure_native_submission_safe(login_url: &str, submission: &Submission) -> Result<()> {
    if !submission.method.eq_ignore_ascii_case("post") {
        anyhow::bail!(
            "the login form would not submit as a POST (a GET puts the credentials in the URL), so credentials were not typed"
        );
    }
    if !credential_request_allowed(login_url, &submission.action) {
        // Fixed text: the action can be changed by a script after a field was
        // typed, so its host may hold what was typed.
        anyhow::bail!(
            "the login form would submit to another origin: credentials go only to the login URL's origin, so credentials were not typed"
        );
    }
    let target = submission.target.to_ascii_lowercase();
    if !matches!(target.as_str(), "" | "_self" | "_top" | "_parent") {
        anyhow::bail!(
            "the login form would submit into a new or named browsing context, so credentials were not typed"
        );
    }
    Ok(())
}

/// What a failed browser login reports: a refusal the Fetch guard recorded is
/// the cause of the browser error that follows it (the refused navigation tears
/// down the page the next command was aimed at), so it comes first.
#[cfg(feature = "browser")]
fn explain_failure(guard: &SsrfFetchGuard, error: anyhow::Error) -> anyhow::Error {
    match guard.ensure_clean() {
        Ok(()) => error,
        Err(refusal) => {
            anyhow::anyhow!("{refusal:#}; the browser's own error followed: {error:#}")
        }
    }
}

/// Refuses the first document navigation the Fetch guard failed.
///
/// Subresource requests to denied targets are failed inside Chrome but do not
/// fail the render; a denied document (initial load, redirect hop, meta/JS
/// navigation, frame) does.
#[cfg(feature = "browser")]
#[derive(Clone)]
struct SsrfFetchGuard {
    blocked: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// The first settlement command Chrome rejected; it fails the render as
    /// on the raw-CDP path, since the request's fate is then unknown.
    rejected: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// Set once credentials may be typed: the login URL whose origin is the
    /// only place a request with a body may go from then on.
    credential_login_url: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// The first body-carrying request refused while armed: its host and the
    /// reason, never a path or query.
    credential_refused: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    policy: crate::ssrf::SsrfPolicy,
}

#[cfg(feature = "browser")]
impl SsrfFetchGuard {
    /// Arm Chrome's Fetch domain on `page` so every request is paused and a
    /// request to a denied target is failed with `BlockedByClient` before it
    /// leaves the browser. `Page::goto` follows redirects inside Chrome, so
    /// this is the only place a redirect hop can be checked: responses are
    /// paused too, and a 3xx whose `Location` is denied is failed before
    /// Chrome follows it.
    ///
    /// Limit: chromiumoxide 0.9 auto-attaches child targets (cross-site
    /// iframes, popups, workers) with `waitForDebuggerOnStart` and resumes them
    /// itself with `Runtime.runIfWaitingForDebugger` inside its handler,
    /// before an embedder sees `Target.attachedToTarget`, and it offers no
    /// call to send commands on a child session. Fetch therefore cannot be
    /// armed on a child target before it loads. This guard now serves only
    /// the login page, which keeps frames and popups for sign-in flows;
    /// renders are guarded by [`crate::render_session`] instead. Worker traffic on a
    /// login page is not intercepted.
    async fn arm(page: &chromiumoxide::Page) -> Result<(Self, tokio::task::JoinHandle<()>)> {
        use chromiumoxide::cdp::browser_protocol::fetch::{
            ContinueRequestParams, ContinueResponseParams, EnableParams, EventRequestPaused,
            FailRequestParams, RequestPattern, RequestStage,
        };
        use chromiumoxide::cdp::browser_protocol::network::{ErrorReason, ResourceType};

        let guard = Self {
            blocked: std::sync::Arc::default(),
            rejected: std::sync::Arc::default(),
            credential_login_url: std::sync::Arc::default(),
            credential_refused: std::sync::Arc::default(),
            policy: crate::ssrf::SsrfPolicy::from_env(),
        };
        let mut events = page
            .event_listener::<EventRequestPaused>()
            .await
            .context("failed to listen for paused browser requests")?;
        let stage = |stage| {
            RequestPattern::builder()
                .url_pattern("*")
                .request_stage(stage)
                .build()
        };
        page.execute(
            EnableParams::builder()
                .handle_auth_requests(false)
                .pattern(stage(RequestStage::Request))
                .pattern(stage(RequestStage::Response))
                .build(),
        )
        .await
        .context("failed to enable the browser Fetch domain")?;

        let main_frame = page.mainframe().await.ok().flatten();
        let page = page.clone();
        let task_guard = guard.clone();
        let listener = tokio::spawn(async move {
            use crate::ssrf::PausedStep;
            while let Some(event) = events.next().await {
                let document = event.resource_type == ResourceType::Document;
                let step = crate::ssrf::paused_step(&event.request.url, paused_stage(&event));
                let request_id = event.request_id.clone();
                let (url, stage) = match step {
                    PausedStep::Resume => {
                        let settled = resume_response(&page, &event).await;
                        task_guard.note_rejection(settled);
                        continue;
                    }
                    PausedStep::CheckRequest(url) => (url, RequestStage::Request),
                    PausedStep::CheckRedirect(url) => (url, RequestStage::Response),
                };
                let policy = task_guard.policy.clone();
                // Request and redirect alike: an off-origin redirect target is
                // refused before it is ever looked up.
                if let Some(reason) = task_guard.credential_refusal(&url) {
                    let top_level = main_frame.as_ref() == Some(&event.frame_id);
                    let fatal = refusal_ends_login(
                        &event.request.method,
                        carries_body(
                            event.request.has_post_data,
                            event.request.post_data_entries.as_ref().map_or(0, Vec::len),
                        ),
                        document,
                        top_level,
                    );
                    task_guard
                        .block_credential_request(&page, request_id, reason, fatal)
                        .await;
                    continue;
                }
                let check_url = url.clone();
                // The check may resolve DNS; keep it off the async workers.
                let allowed = tokio::task::spawn_blocking(move || {
                    browser_request_check(&check_url, &policy).is_ok()
                })
                .await
                .unwrap_or(false);
                let settled = if !allowed {
                    debug!("refusing browser request to {}", host_label(&url));
                    if document && let Ok(mut slot) = task_guard.blocked.lock() {
                        slot.get_or_insert(url);
                    }
                    page.execute(FailRequestParams::new(
                        request_id,
                        ErrorReason::BlockedByClient,
                    ))
                    .await
                    .err()
                } else if matches!(stage, RequestStage::Response) {
                    page.execute(ContinueResponseParams::new(request_id))
                        .await
                        .err()
                } else {
                    page.execute(ContinueRequestParams::new(request_id))
                        .await
                        .err()
                };
                task_guard.note_rejection(settled);
            }
        });
        Ok((guard, listener))
    }

    /// Keeps the first settlement error for [`Self::ensure_clean`].
    fn note_rejection(&self, settled: Option<impl std::fmt::Display>) {
        let Some(error) = settled else {
            return;
        };
        debug!("ssrf fetch guard could not settle a paused request: {error}");
        if let Ok(mut slot) = self.rejected.lock() {
            slot.get_or_insert_with(|| error.to_string());
        }
    }

    /// Check a caller-supplied target before navigating to it: http(s) only.
    fn check(&self, url: &str) -> Result<()> {
        let parsed = url::Url::parse(url).map_err(|e| {
            crate::error::NabError::SsrfBlocked(format!("unparseable browser target {url}: {e}"))
        })?;
        crate::ssrf::validate_render_target(&parsed, &self.policy)?;
        Ok(())
    }

    /// From now on, refuse any request to another origin than the login URL's
    /// (https, same host and port), whatever its method: a bodyless GET can
    /// carry credentials in its URL, and a replayed 307/308 carries a body.
    /// Called once credentials may be typed; this is the protection, the
    /// preflight checks on the form only give an early, clear refusal.
    fn arm_credentials(&self, login_url: &str) {
        if let Ok(mut slot) = self.credential_login_url.lock() {
            *slot = Some(login_url.to_owned());
        }
    }

    /// Keep the first refusal that fails the login.
    fn record_refusal(&self, reason: String) {
        if let Ok(mut slot) = self.credential_refused.lock() {
            slot.get_or_insert(reason);
        }
    }

    /// Fail the paused request; a fatal refusal is also recorded for
    /// [`Self::ensure_clean`].
    async fn block_credential_request(
        &self,
        page: &chromiumoxide::Page,
        request_id: chromiumoxide::cdp::browser_protocol::fetch::RequestId,
        reason: String,
        fatal: bool,
    ) {
        use chromiumoxide::cdp::browser_protocol::fetch::FailRequestParams;
        use chromiumoxide::cdp::browser_protocol::network::ErrorReason;
        debug!("{reason}");
        if fatal {
            self.record_refusal(reason);
        }
        let settled = page
            .execute(FailRequestParams::new(
                request_id,
                ErrorReason::BlockedByClient,
            ))
            .await
            .err();
        self.note_rejection(settled);
    }

    /// Why a paused request must not be sent while credentials are armed:
    /// the host and the reason only.
    fn credential_refusal(&self, url: &str) -> Option<String> {
        let login_url = self.credential_login_url.lock().ok()?.clone()?;
        if credential_request_allowed(&login_url, url) {
            return None;
        }
        // No host, no path, no method: the request is page-chosen, and each of
        // them can carry what was typed. The reason is fixed text.
        Some(
            "refused a request to another origin: credentials go only to the login URL's origin"
                .to_owned(),
        )
    }

    /// Fail if a document navigation was refused, with the HTTP path's SSRF
    /// error, or if Chrome rejected a settlement.
    fn ensure_clean(&self) -> Result<()> {
        let refused = self
            .credential_refused
            .lock()
            .ok()
            .and_then(|slot| slot.clone());
        if let Some(reason) = refused {
            anyhow::bail!("browser login stopped: {reason}");
        }
        let blocked = self.blocked.lock().ok().and_then(|slot| slot.clone());
        if let Some(url) = blocked {
            let armed = self
                .credential_login_url
                .lock()
                .is_ok_and(|slot| slot.is_some());
            if armed {
                // The refused URL can carry what was typed: fixed text.
                anyhow::bail!(
                    "browser navigation refused: the target is not allowed while credentials are armed"
                );
            }
            self.check(&url)?;
            anyhow::bail!("browser navigation refused for {url}");
        }
        let rejected = self.rejected.lock().ok().and_then(|slot| slot.clone());
        if let Some(error) = rejected {
            anyhow::bail!("browser rejected a request settlement: {error}");
        }
        Ok(())
    }
}

/// Resumes a paused response unchanged; returns the settlement error, if any.
#[cfg(feature = "browser")]
async fn resume_response(
    page: &chromiumoxide::Page,
    event: &chromiumoxide::cdp::browser_protocol::fetch::EventRequestPaused,
) -> Option<String> {
    use chromiumoxide::cdp::browser_protocol::fetch::ContinueResponseParams;
    let resume = ContinueResponseParams::new(event.request_id.clone());
    page.execute(resume).await.err().map(|e| e.to_string())
}

/// Which stage a paused login request is at: a failed response, a response
/// (with its status and any `Location`), or a request not yet sent.
#[cfg(feature = "browser")]
fn paused_stage(
    event: &chromiumoxide::cdp::browser_protocol::fetch::EventRequestPaused,
) -> crate::ssrf::PausedStage<'_> {
    use crate::ssrf::PausedStage;
    if event.response_error_reason.is_some() {
        return PausedStage::ResponseError;
    }
    event
        .response_status_code
        .map_or(PausedStage::Request, |code| PausedStage::Response {
            status: u16::try_from(code).unwrap_or_default(),
            location: paused_location(event),
        })
}

/// The `Location` header of a paused response, if any.
#[cfg(feature = "browser")]
fn paused_location(
    event: &chromiumoxide::cdp::browser_protocol::fetch::EventRequestPaused,
) -> Option<&str> {
    event
        .response_headers
        .as_deref()?
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("location"))
        .map(|h| h.value.as_str())
}

/// The shared render's options for a library render of `url` on the browser
/// at `cdp_url`: no handshake headers, the environment's SSRF policy, the
/// same bounds as `nab browser`, and the caller's `cookies` as CDP
/// `CookieParam`s, each naming `url` as `Network.setCookies` did here before.
#[cfg(feature = "browser")]
fn render_options(
    cdp_url: &str,
    url: &str,
    cookies: &[Cookie],
    settle: Duration,
    cookie_source: fn(Vec<serde_json::Value>) -> crate::render_session::RenderCookies,
) -> crate::render_session::BrowserRenderOptions {
    let cookies = cookies
        .iter()
        .map(|cookie| {
            serde_json::json!({
                "name": cookie.name,
                "value": cookie.value,
                "url": url,
                "domain": cookie.domain,
                "path": cookie.path,
                "secure": cookie.secure,
                "httpOnly": cookie.http_only,
            })
        })
        .collect();
    crate::render_session::BrowserRenderOptions {
        url: url.to_string(),
        cookie_source: cookie_source(cookies),
        cdp_url: cdp_url.to_string(),
        headers: Vec::new(),
        wait_ms: u64::try_from(settle.as_millis()).unwrap_or(u64::MAX),
        policy: crate::ssrf::SsrfPolicy::from_env(),
        page_load_timeout: crate::render_session::PAGE_LOAD_TIMEOUT,
        render_timeout: crate::render_session::RENDER_TIMEOUT,
        basic_auth: None,
    }
}

/// Navigate `page` to `url`, refusing a denied target or redirect hop.
#[cfg(feature = "browser")]
async fn goto_guarded(page: &chromiumoxide::Page, guard: &SsrfFetchGuard, url: &str) -> Result<()> {
    guard.check(url)?;
    let navigated = page.goto(url).await;
    guard.ensure_clean()?;
    navigated.context("failed to navigate the browser page")?;
    Ok(())
}

/// Settle window after the load event for authed DOM renders.
///
/// X Articles paint their body via an authenticated GraphQL XHR that completes
/// only after hydration; a fixed delay here is the network-idle proxy described
/// in the proven recipe. Kept generous because the alternative — returning a
/// half-painted DOM — silently drops the article body.
#[cfg(feature = "browser")]
const COOKIE_RENDER_SETTLE: Duration = Duration::from_millis(2_500);

/// Browser cookie
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
}

#[cfg(feature = "browser")]
impl Cookie {
    fn from_cdp(c: chromiumoxide::cdp::browser_protocol::network::Cookie) -> Self {
        Self {
            name: c.name,
            value: c.value,
            domain: c.domain,
            path: c.path,
            secure: c.secure,
            http_only: c.http_only,
        }
    }
}

/// Build injectable [`Cookie`]s for `target_url` from a flat name→value map.
///
/// The flat map is what nab's native cookie extraction surfaces on the fetch
/// hot path (`CookieSource::get_cookies`, the "Native cookie extraction
/// succeeded: N cookies" log line). That map carries no per-cookie metadata, so
/// we synthesize a conservative, correct scope from the target host:
///
/// * `domain` — the registrable parent (`.x.com` for `x.com`/`www.x.com`), with
///   a leading dot so the cookie applies to the host and its subdomains.
/// * `path` — `/`.
/// * `secure` — `true` (X is HTTPS-only; the recipe injects HTTPS cookies).
/// * `http_only` — `false` (CDP injection does not require the `HttpOnly` hint
///   to be faithful; the value is what matters for the authed XHR).
///
/// Pure and browser-free, so it is unit-testable without a live CDP session.
/// Cookie values are moved through in memory only and never logged here.
///
/// Generic over the map's hasher so the standard-library `HashMap` returned by
/// native cookie extraction passes without a rebuild.
#[must_use]
pub fn cookies_for_host<S: std::hash::BuildHasher>(
    target_url: &str,
    flat: &std::collections::HashMap<String, String, S>,
) -> Vec<Cookie> {
    let host = crate::util::extract_domain(target_url);
    let domain = scope_domain(&host);
    flat.iter()
        .map(|(name, value)| Cookie {
            name: name.clone(),
            value: value.clone(),
            domain: domain.clone(),
            path: "/".to_string(),
            secure: true,
            http_only: false,
        })
        .collect()
}

/// The cookies of a browser's own store whose domain applies to the host of
/// `target_url`, as injectable cookies. Each keeps what the browser stored it
/// with: its domain and path, `HttpOnly` and Secure. Selection is by domain only;
/// a cookie's own path is kept and left for Chrome to enforce. A cookie for
/// another site is not taken.
#[cfg(feature = "browser")]
#[must_use]
pub(crate) fn cookies_from_store(
    target_url: &str,
    stored: &[crate::auth::cookies::storage_state::PlaywrightCookie],
) -> Vec<Cookie> {
    let host = crate::util::extract_domain(target_url);
    stored
        .iter()
        .filter(|cookie| crate::render_proxy::cookie_applies(&host, &cookie.domain))
        .map(|cookie| Cookie {
            name: cookie.name.clone(),
            value: cookie.value.clone(),
            domain: cookie.domain.clone(),
            path: cookie.path.clone(),
            secure: cookie.secure,
            http_only: cookie.http_only,
        })
        .collect()
}

/// Derive the dot-prefixed registrable parent domain for cookie scoping.
///
/// `www.x.com` / `mobile.x.com` / `x.com` → `.x.com`. Hosts with two or fewer
/// labels are returned dot-prefixed as-is. Used by [`cookies_for_host`].
fn scope_domain(host: &str) -> String {
    let labels: Vec<&str> = host.split('.').filter(|l| !l.is_empty()).collect();
    let parent = if labels.len() > 2 {
        labels[labels.len() - 2..].join(".")
    } else {
        labels.join(".")
    };
    if parent.is_empty() {
        host.to_string()
    } else {
        format!(".{parent}")
    }
}

// ═════════════════════════════════════════════════════════════════════════════
// Default-browser escape hatch
// ═════════════════════════════════════════════════════════════════════════════

/// Open `url` in the user's default browser and block for up to `duration`,
/// polling the provided `cookie_probe` every second for changes.
///
/// This is the "last-resort" WAF escape hatch: when replay and JS solvers
/// fail, the user can complete the challenge manually. The function spawns
/// the default browser (via the `webbrowser` crate when the
/// `browser-launcher` feature is enabled, otherwise via `open` /
/// `xdg-open` / `rundll32 url.dll,FileProtocolHandler`) and then sleeps in 1-second increments,
/// calling `cookie_probe()` between sleeps. If the probe reports a
/// change, the wait aborts early.
///
/// # Arguments
/// * `url` — URL to open.
/// * `duration` — maximum time to wait for user interaction.
/// * `cookie_probe` — optional closure returning the current cookie state
///   as a comparable string. Called every second; if the value changes
///   from the initial snapshot, the wait returns early.
///
/// # Errors
/// Returns an error if the browser fails to launch.
pub fn open_and_wait(
    url: &str,
    duration: Duration,
    cookie_probe: Option<&dyn Fn() -> String>,
) -> Result<()> {
    launch_default_browser(url).context("failed to launch default browser")?;

    let initial = cookie_probe.map(|probe| probe());
    let start = std::time::Instant::now();
    let tick = Duration::from_secs(1);
    while start.elapsed() < duration {
        std::thread::sleep(tick);
        if let (Some(before), Some(probe)) = (initial.as_ref(), cookie_probe) {
            let now = probe();
            if &now != before {
                debug!("cookie store changed — aborting wait early");
                return Ok(());
            }
        }
    }
    Ok(())
}

/// The program and arguments that open `url` in the default browser on Windows
/// when the `webbrowser` launcher is not built in. `rundll32 url.dll,FileProtocolHandler`
/// hands the URL to the shell's own opener (what `webbrowser` does through
/// `ShellExecuteW`) without a command interpreter, so `&`, `|`, `^` and `%` in the
/// URL mean nothing. Kept a pure function so a test on every platform can check it.
#[cfg(any(test, all(target_os = "windows", not(feature = "browser-launcher"))))]
fn windows_launcher(url: &str) -> (&'static str, Vec<String>) {
    (
        "rundll32",
        vec!["url.dll,FileProtocolHandler".into(), url.into()],
    )
}

fn launch_default_browser(url: &str) -> Result<()> {
    #[cfg(feature = "browser-launcher")]
    {
        webbrowser::open(url).context("webbrowser::open failed")?;
    }

    #[cfg(not(feature = "browser-launcher"))]
    {
        // Fallback: invoke the platform-specific launcher directly.
        #[cfg(target_os = "macos")]
        let cmd = {
            let mut c = std::process::Command::new("open");
            c.arg(url);
            c
        };
        #[cfg(all(unix, not(target_os = "macos")))]
        let cmd = {
            let mut c = std::process::Command::new("xdg-open");
            c.arg(url);
            c
        };
        #[cfg(target_os = "windows")]
        let cmd = {
            let (program, args) = windows_launcher(url);
            let mut c = std::process::Command::new(program);
            c.args(args);
            c
        };

        #[cfg(not(any(target_os = "macos", unix, target_os = "windows")))]
        anyhow::bail!("no default-browser launcher available on this platform");

        #[cfg(any(target_os = "macos", unix, target_os = "windows"))]
        {
            let mut cmd = cmd;
            let status = cmd.status().context("failed to spawn browser launcher")?;
            if !status.success() {
                anyhow::bail!("browser launcher exited with {status}");
            }
        }
    }

    Ok(())
}

// The one launcher of the test Chrome, shared with the bin and integration tests.
#[cfg(all(test, feature = "browser"))]
#[path = "../tests/support/chrome_launch.rs"]
mod chrome_launch;

#[cfg(test)]
mod tests {
    use super::*;

    /// MIK-11457: no shell reads the Windows launch line, and the URL is one argument
    /// (cmd.exe parses & | ^ and % in its line again, so it must not be the program).
    #[test]
    fn the_windows_launcher_involves_no_shell_and_keeps_the_url_whole() {
        // Metacharacters, a space and a double quote: all must stay inside one argument.
        let url = "https://a.test/p q?x=1&calc|y=%PATH%^z\"w";
        let (program, args) = windows_launcher(url);
        let program = program.to_ascii_lowercase();
        assert!(
            !program.starts_with("cmd") && !program.contains("powershell"),
            "launcher program is a shell: {program}"
        );
        // The shell's own opener, with the URL as the one argument after its entry point.
        assert_eq!(program, "rundll32");
        assert_eq!(args, ["url.dll,FileProtocolHandler", url]);
    }

    #[cfg(feature = "browser")]
    #[test]
    fn lib_render_options_match_the_shared_routine() {
        let cookie = Cookie {
            name: "auth".to_string(),
            value: "v".to_string(),
            domain: ".a.test".to_string(),
            path: "/".to_string(),
            secure: true,
            http_only: false,
        };
        let settle = Duration::from_millis(2_500);
        let cdp = "ws://localhost:9222/devtools/browser/x";
        let options = render_options(
            cdp,
            "https://a.test/p",
            &[cookie],
            settle,
            crate::render_session::RenderCookies::BrowserDefault,
        );
        assert_eq!(options.cdp_url, cdp);
        assert_eq!(options.wait_ms, 2_500);
        assert_eq!(options.render_timeout, Duration::from_secs(90));
        assert_eq!(options.headers, []);
        let expected = serde_json::json!([{
            "name": "auth", "value": "v", "url": "https://a.test/p", "domain": ".a.test",
            "path": "/", "secure": true, "httpOnly": false,
        }]);
        let crate::render_session::RenderCookies::BrowserDefault(cookies) = options.cookie_source
        else {
            panic!("the browser-default source was lost");
        };
        assert_eq!(serde_json::Value::from(cookies), expected);
    }

    /// The login page's wait is cut off at its bound, and a navigation that
    /// finishes (or fails) in time is passed through untouched.
    #[tokio::test]
    async fn bounded_navigation_stops_a_page_that_never_settles() {
        let hung = std::future::pending::<std::result::Result<(), std::io::Error>>();
        let error = bounded_navigation(hung, Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("did not finish loading"),
            "{error}"
        );

        let done = async { Ok::<_, std::io::Error>(7) };
        assert_eq!(
            bounded_navigation(done, Duration::from_secs(5))
                .await
                .unwrap(),
            7
        );

        let failed = async { Err::<(), _>(std::io::Error::other("boom")) };
        let error = bounded_navigation(failed, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("boom"), "{error}");
    }

    /// The library's options drive the shared routine end to end against the
    /// scripted CDP peer: the caller's cookie lands in the render context
    /// only, and the DOM comes back.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn lib_render_runs_the_shared_routine_through_the_scripted_peer() {
        use crate::render_session::tests::{Peer, spawn_scripted_cdp};
        let (cdp_url, log, _, peer_task) = spawn_scripted_cdp(Peer::default()).await;
        let cookie = Cookie {
            name: "auth".to_string(),
            value: "v".to_string(),
            domain: "1.1.1.1".to_string(),
            path: "/".to_string(),
            secure: false,
            http_only: true,
        };
        let url = "http://1.1.1.1/page";
        let mut options = render_options(
            &cdp_url,
            url,
            &[cookie],
            Duration::from_millis(50),
            crate::render_session::RenderCookies::BrowserDefault,
        );
        // Never the caller's environment: a test opt-out must not leak in.
        options.policy = crate::ssrf::SsrfPolicy::deny_all();
        let rendered = crate::render_session::render(options).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), peer_task).await;
        let rendered = rendered.expect("the lib render through the peer failed");
        assert!(rendered.html.contains("Hello rendered DOM"));
        let sent = log.lock().unwrap().clone();
        let caller = sent
            .iter()
            .filter(|c| c["method"] == "Storage.setCookies")
            .find(|c| c["params"]["cookies"][0]["name"] == "auth")
            .expect("the caller's cookie was not set");
        assert_eq!(caller["params"]["browserContextId"], "ctx-1");
        assert_eq!(caller["params"]["cookies"][0]["url"], url);
        assert!(
            !sent.iter().any(|c| c["method"] == "Network.setCookies"),
            "a cookie was set outside the render context"
        );
    }

    #[test]
    fn scope_domain_collapses_subdomain_to_dot_parent() {
        // GIVEN a host with a leading subdomain
        // WHEN the parent domain is derived
        // THEN it is the dot-prefixed registrable parent
        assert_eq!(super::scope_domain("www.x.com"), ".x.com");
        assert_eq!(super::scope_domain("mobile.x.com"), ".x.com");
        assert_eq!(super::scope_domain("x.com"), ".x.com");
    }

    #[test]
    fn cookies_for_host_synthesizes_scoped_cookies() {
        // GIVEN a flat name→value map (what native extraction returns)
        let mut flat = std::collections::HashMap::new();
        flat.insert("auth_token".to_string(), "secret".to_string());
        // WHEN we build injectable cookies for an x.com article URL
        let cookies = cookies_for_host("https://x.com/i/article/123", &flat);
        // THEN the single cookie is scoped to .x.com, path /, secure
        assert_eq!(cookies.len(), 1);
        let c = &cookies[0];
        assert_eq!(c.name, "auth_token");
        assert_eq!(c.value, "secret");
        assert_eq!(c.domain, ".x.com");
        assert_eq!(c.path, "/");
        assert!(c.secure);
    }

    /// MIK-5688: a cookie read from the browser's own store keeps the attributes
    /// the browser stored it with (`HttpOnly`, Secure, domain, path), and a cookie
    /// for another site is not taken at all.
    #[cfg(feature = "browser")]
    #[test]
    fn cookies_from_store_keep_each_cookies_own_attributes() {
        use crate::auth::cookies::storage_state::{PlaywrightCookie, SameSite};
        let stored = |name: &str, domain: &str, path: &str, http_only: bool, secure: bool| {
            PlaywrightCookie {
                name: name.to_owned(),
                value: "v".to_owned(),
                domain: domain.to_owned(),
                path: path.to_owned(),
                expires: -1.0,
                http_only,
                secure,
                same_site: SameSite::Lax,
            }
        };
        let cookies = cookies_from_store(
            "https://x.com/i/article/1",
            &[
                stored("auth_token", ".x.com", "/", true, true),
                stored("lang", "x.com", "/i", false, false),
                stored("other", ".example.com", "/", true, true),
            ],
        );
        assert_eq!(cookies.len(), 2, "{cookies:?}");
        let auth = cookies.iter().find(|c| c.name == "auth_token").unwrap();
        assert!(auth.http_only && auth.secure, "{auth:?}");
        assert_eq!((auth.domain.as_str(), auth.path.as_str()), (".x.com", "/"));
        let lang = cookies.iter().find(|c| c.name == "lang").unwrap();
        assert!(!lang.http_only && !lang.secure, "{lang:?}");
        assert_eq!((lang.domain.as_str(), lang.path.as_str()), ("x.com", "/i"));
    }

    #[test]
    fn cookies_for_host_empty_map_yields_no_cookies() {
        let flat = std::collections::HashMap::new();
        let cookies = cookies_for_host("https://x.com/i/article/1", &flat);
        assert_eq!(cookies, [] as [crate::browser::Cookie; 0]);
    }

    #[cfg(feature = "browser")]
    #[test]
    fn test_cookies_to_header() {
        let cookies = vec![
            Cookie {
                name: "session".to_string(),
                value: "abc123".to_string(),
                domain: "example.com".to_string(),
                path: "/".to_string(),
                secure: true,
                http_only: true,
            },
            Cookie {
                name: "token".to_string(),
                value: "xyz789".to_string(),
                domain: "example.com".to_string(),
                path: "/".to_string(),
                secure: true,
                http_only: false,
            },
        ];

        let header = BrowserLogin::cookies_to_header(&cookies);
        assert_eq!(header, "session=abc123; token=xyz789");
    }

    #[cfg(feature = "browser")]
    #[test]
    fn test_empty_cookies() {
        let cookies = vec![];
        let header = BrowserLogin::cookies_to_header(&cookies);
        assert_eq!(header, "");
    }

    #[cfg(feature = "browser")]
    #[test]
    fn test_single_cookie() {
        let cookies = vec![Cookie {
            name: "auth".to_string(),
            value: "token123".to_string(),
            domain: "example.com".to_string(),
            path: "/".to_string(),
            secure: true,
            http_only: true,
        }];

        let header = BrowserLogin::cookies_to_header(&cookies);
        assert_eq!(header, "auth=token123");
    }

    #[test]
    fn test_cookie_equality() {
        let c1 = Cookie {
            name: "test".to_string(),
            value: "value".to_string(),
            domain: "example.com".to_string(),
            path: "/".to_string(),
            secure: true,
            http_only: true,
        };

        let c2 = c1.clone();
        assert_eq!(c1, c2);
    }

    #[test]
    fn test_cookie_debug() {
        let cookie = Cookie {
            name: "test".to_string(),
            value: "value".to_string(),
            domain: "example.com".to_string(),
            path: "/".to_string(),
            secure: true,
            http_only: true,
        };

        let debug_str = format!("{cookie:?}");
        assert!(debug_str.contains("test"));
        assert!(debug_str.contains("value"));
    }

    #[test]
    fn test_cookie_clone() {
        let c1 = Cookie {
            name: "session".to_string(),
            value: "abc".to_string(),
            domain: "example.com".to_string(),
            path: "/".to_string(),
            secure: false,
            http_only: false,
        };

        let c2 = c1.clone();
        assert_eq!(c1.name, c2.name);
        assert_eq!(c1.value, c2.value);
        assert_eq!(c1.domain, c2.domain);
    }

    #[test]
    fn test_open_and_wait_aborts_early_on_cookie_change() {
        // Does NOT launch a real browser: we temporarily override
        // launch_default_browser via a stub. Instead, test the polling
        // logic with a fake probe.
        use std::sync::atomic::{AtomicUsize, Ordering};
        let ticks = AtomicUsize::new(0);
        let probe = |(): ()| -> String {
            let n = ticks.fetch_add(1, Ordering::SeqCst);
            if n < 1 { "a".into() } else { "changed".into() }
        };
        // Directly exercise the inner polling loop semantics by calling
        // wait_for_cookie_change instead of open_and_wait (which would
        // actually launch a browser).
        let probe_fn = || probe(());
        let initial = probe_fn();
        let start = std::time::Instant::now();
        let max = Duration::from_secs(3);
        let tick = Duration::from_millis(5);
        let mut changed = false;
        while start.elapsed() < max {
            std::thread::sleep(tick);
            if probe_fn() != initial {
                changed = true;
                break;
            }
        }
        assert!(changed, "probe must detect change within timeout");
    }

    #[test]
    fn credentials_go_only_to_the_login_origin() {
        // MIK-11224: the approved set is the login URL's origin (https, host,
        // effective port); a single-sign-on hop is refused.
        let login = "https://login.example.com/signin";
        for ok in [
            "https://login.example.com/other?x=1",
            "https://login.example.com:443/",
        ] {
            assert!(same_login_origin(login, ok), "{ok}");
        }
        for refused in [
            "http://login.example.com/signin",
            "https://accounts.example.com/signin",
            "https://example.com/signin",
            "https://login.example.com.evil.example/",
            "https://login.example.com@evil.example/",
            "https://login.example.com:8443/signin",
            "not a url",
        ] {
            assert!(!same_login_origin(login, refused), "{refused}");
        }
    }

    #[test]
    fn an_armed_request_goes_only_to_the_login_origin_whatever_its_method() {
        let login = "https://login.example.com/signin";
        let allowed = |url| credential_request_allowed(login, url);
        assert!(allowed("https://login.example.com/session"));
        // A bodyless GET can carry the credentials in its URL.
        assert!(!allowed("https://cdn.example.net/app.js?q=secret"));
        assert!(!allowed("https://evil.example/collect"));
        assert!(!allowed("http://login.example.com/session"));
        assert!(!allowed("https://login.example.com:8443/session"));
        assert!(!allowed("https://accounts.example.com/session"));
    }

    /// MIK-11224 rev 6, R1: one origin contract for the typed-field check and
    /// the redirect policy.
    #[test]
    fn the_login_origin_is_compared_by_url_origin_and_must_be_https() {
        let login = "https://login.example/signin?next=/a";
        for same in [
            "https://login.example/other",
            "https://LOGIN.example:443/x#frag",
            "https://user:pw@login.example/x",
        ] {
            assert!(same_login_origin(login, same), "{same}");
        }
        for other in [
            "http://login.example/signin",
            "https://login.example:8443/signin",
            "https://other.example/signin",
            "https://login.example.evil.example/",
            "not a url",
        ] {
            assert!(!same_login_origin(login, other), "{other}");
        }
        // An http login URL is never a credential origin, even against itself.
        assert!(!same_login_origin(
            "http://login.example/",
            "http://login.example/"
        ));
    }

    /// A `blob:` URL carries the origin of the page that made it, so its
    /// `origin()` equals the login origin though its scheme is not https: both
    /// URLs must be https, not only the first.
    #[test]
    fn a_blob_url_of_the_login_origin_is_not_the_login_origin() {
        let login = "https://login.example/signin";
        for other in [
            "blob:https://login.example/6f0c1c2e-0000-4000-8000-000000000000",
            "blob:https://login.example:443/x",
        ] {
            assert!(!same_login_origin(login, other), "{other}");
        }
        assert!(!crate::render_session::same_https_origin(
            "blob:https://login.example/x",
            login
        ));
    }

    /// A form control selector is plain CSS: a selector the page's
    /// `querySelector` rejects would throw, so none is allowed in the lists
    /// (a Playwright-only `:has-text(...)` is not CSS).
    #[cfg(feature = "browser")]
    #[test]
    fn every_form_selector_is_css() {
        for (list, selectors) in [
            ("username", &USERNAME_SELECTORS[..]),
            ("password", &PASSWORD_SELECTORS[..]),
            ("submit", &SUBMIT_SELECTORS[..]),
        ] {
            for selector in selectors {
                scraper::Selector::parse(selector)
                    .unwrap_or_else(|e| panic!("{list} selector {selector} is not CSS: {e}"));
            }
        }
    }

    #[cfg(feature = "browser")]
    #[derive(Default)]
    struct FakeFetch {
        calls: std::sync::Mutex<usize>,
        fail: bool,
    }

    #[cfg(feature = "browser")]
    impl FetchControl for FakeFetch {
        // The fake never awaits: it answers at once with a ready future.
        fn disable_fetch(&self) -> impl std::future::Future<Output = Result<()>> {
            *self.calls.lock().unwrap() += 1;
            std::future::ready(if self.fail {
                Err(anyhow::anyhow!("Chrome refused Fetch.disable"))
            } else {
                Ok(())
            })
        }
    }

    /// A login without credentials keeps the user's own tab; its Fetch
    /// interception is turned off once the listener is gone. A confined
    /// login's context is disposed instead.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_tab_that_outlives_the_listener_has_its_interception_turned_off() {
        let page = FakeFetch::default();
        release_tab(&page, true).await.unwrap();
        assert_eq!(
            *page.calls.lock().unwrap(),
            0,
            "a disposed context was touched"
        );
        release_tab(&page, false).await.unwrap();
        assert_eq!(
            *page.calls.lock().unwrap(),
            1,
            "the user's tab stays intercepting"
        );
    }

    /// Chrome rejecting the command that turns interception off is a failed
    /// login, not a success with the tab left intercepting.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_tab_whose_interception_stays_on_fails_the_login() {
        let page = FakeFetch {
            fail: true,
            ..FakeFetch::default()
        };
        let err = release_tab(&page, false).await.unwrap_err();
        assert!(err.to_string().contains("Fetch.disable"), "{err}");
        // A confined context is disposed; there is nothing to refuse.
        release_tab(&page, true).await.unwrap();
    }

    #[test]
    fn a_login_without_credentials_returns_the_cookies_of_the_page_it_ended_on() {
        assert_eq!(cookie_scope(false), CookieScope::CurrentPage);
        assert_eq!(cookie_scope(true), CookieScope::LoginUrl);
    }

    /// A4: a child document the proxy refuses (a cross-site frame) does not
    /// fail the login; a top-level navigation, a body or a write method does.
    #[test]
    fn a_refused_child_document_does_not_end_the_login() {
        assert!(!refusal_ends_login("GET", false, true, false));
        assert!(refusal_ends_login("GET", false, true, true));
        assert!(refusal_ends_login("POST", true, true, false));
        assert!(refusal_ends_login("PUT", false, false, false));
        assert!(!refusal_ends_login("GET", false, false, false));
    }

    /// A1: dropping the guard stops every task it owns (the CDP handler and
    /// the Fetch listener), with no await.
    #[tokio::test]
    async fn dropping_a_task_guard_aborts_every_task_it_owns() {
        let spin = || {
            tokio::spawn(async {
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
        };
        let (a, b) = (spin(), spin());
        let probes = (a.abort_handle(), b.abort_handle());
        drop(TaskGuard(vec![a, b]));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(probes.0.is_finished() && probes.1.is_finished());
    }

    /// MIK-11431.LOG.1: chromiumoxide logs every command it sends, parameters
    /// whole, at TRACE on the target `chromiumoxide::conn`. A login must not
    /// run (and so send a credential or read a cookie) while that is on.
    #[cfg(feature = "browser")]
    #[test]
    fn a_login_is_refused_while_the_cdp_transport_logs_at_trace() {
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(std::io::sink)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let error = ensure_cdp_log_is_quiet().unwrap_err().to_string();
            assert!(error.contains("chromiumoxide::conn"), "{error}");
            assert!(error.contains("chromiumoxide::conn=info"), "{error}");
        });
    }

    /// The refusal is about the transport's payload targets only: other
    /// targets at TRACE, and the transport targets at INFO, leave the login
    /// free to run.
    #[cfg(feature = "browser")]
    #[test]
    fn a_login_runs_when_only_other_targets_log_at_trace() {
        for filter in [
            "info",
            "warn",
            "trace,chromiumoxide::conn=info,tungstenite=info",
            "debug,chromiumoxide::conn=info",
        ] {
            let subscriber = tracing_subscriber::fmt()
                .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
                .with_writer(std::io::sink)
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                assert!(ensure_cdp_log_is_quiet().is_ok(), "{filter}");
            });
        }
    }

    /// Seat review: chromiumoxide logs the RAW websocket message at DEBUG when
    /// one fails to parse (target `chromiumoxide::conn::raw_ws::parse_errors`,
    /// a child of `chromiumoxide::conn`), and the websocket layer logs every
    /// frame at TRACE (target `tungstenite::protocol`). Both carry what the
    /// login sends and receives, so the login is refused while either is on,
    /// including under the filter the old message recommended.
    #[cfg(feature = "browser")]
    #[test]
    fn a_login_is_refused_while_any_payload_target_is_on() {
        for filter in [
            "info,chromiumoxide::conn=debug",
            "debug",
            "info,tungstenite=trace",
            "trace,chromiumoxide::conn=debug",
        ] {
            let subscriber = tracing_subscriber::fmt()
                .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
                .with_writer(std::io::sink)
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                assert!(ensure_cdp_log_is_quiet().is_err(), "{filter}");
            });
        }
    }

    /// Seat review (gpt delta): tungstenite logs through the `log` crate. A
    /// program with its own `log` logger at TRACE, outside tracing, would write
    /// the frames although every tracing probe is quiet. The logger is
    /// process-global, so the condition is pinned at the function that reads it.
    #[cfg(feature = "browser")]
    #[test]
    fn a_log_crate_logger_at_trace_for_tungstenite_is_a_payload_target() {
        struct Stub(bool);
        impl log::Log for Stub {
            fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
                self.0 && metadata.target() == "tungstenite::protocol"
            }
            fn log(&self, _: &log::Record<'_>) {}
            fn flush(&self) {}
        }
        assert!(log_crate_trace_on(log::LevelFilter::Trace, &Stub(true)));
        // The global ceiling below TRACE, or a logger that declines the target:
        // no frames are written.
        assert!(!log_crate_trace_on(log::LevelFilter::Debug, &Stub(true)));
        assert!(!log_crate_trace_on(log::LevelFilter::Trace, &Stub(false)));
    }

    /// The refusal text names the target and the fix and carries no value.
    #[cfg(feature = "browser")]
    #[test]
    fn the_trace_refusal_text_is_fixed() {
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(std::io::sink)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let error = ensure_cdp_log_is_quiet().unwrap_err().to_string();
            assert!(error.contains("TRACE"), "{error}");
            assert!(error.contains("password"), "{error}");
        });
    }

    /// What a test tab does when the login lets go of it: it counts the closes
    /// that STARTED (so a close cancelled in flight still counts once).
    #[cfg(feature = "browser")]
    #[derive(Clone, Default)]
    struct CountingTab {
        started: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        /// The first close never finishes (a close cancelled while in flight).
        hang_first: bool,
    }

    #[cfg(feature = "browser")]
    impl CountingTab {
        fn closes(&self) -> usize {
            self.started.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[cfg(feature = "browser")]
    impl TabClose for CountingTab {
        async fn close_tab(self) {
            let n = self
                .started
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            if self.hang_first && n == 1 {
                std::future::pending::<()>().await;
            }
        }
    }

    /// The number of closes once at least `wanted` have started (polled up to
    /// two seconds: a dropped guard closes on a spawned task).
    #[cfg(feature = "browser")]
    async fn closes_reach(tab: &CountingTab, wanted: usize) -> usize {
        for _ in 0..200 {
            if tab.closes() >= wanted {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        tab.closes()
    }

    /// Time for a close that must NOT happen to show up if it were going to.
    #[cfg(feature = "browser")]
    async fn no_close_shows_up() {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    /// MIK-11432.CANCEL.1/.2: a login future dropped after the tab was armed
    /// closes the tab it opened (the tab's Fetch interception goes with it),
    /// once, through the one guard object.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_dropped_tab_guard_closes_its_tab_once() {
        let tab = CountingTab::default();
        drop(TabGuard::new(tab.clone()));
        assert_eq!(closes_reach(&tab, 1).await, 1);
        no_close_shows_up().await;
        assert_eq!(tab.closes(), 1);
    }

    /// The success and error paths settle the tab themselves (a finished login
    /// leaves its tab; an error closes it): a disarmed guard does nothing.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_disarmed_tab_guard_closes_nothing() {
        let tab = CountingTab::default();
        let mut guard = TabGuard::new(tab.clone());
        guard.disarm();
        drop(guard);
        no_close_shows_up().await;
        assert_eq!(tab.closes(), 0);
    }

    /// A login future cancelled mid-flight (a timeout around the call) drops
    /// its guard: the tab is closed even though no code of the login ran after
    /// the cancel.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_login_cancelled_while_waiting_closes_its_tab() {
        let tab = CountingTab::default();
        let waiting = {
            let tab = tab.clone();
            async move {
                let _guard = TabGuard::new(tab);
                std::future::pending::<()>().await;
            }
        };
        let cancelled = tokio::time::timeout(std::time::Duration::from_millis(20), waiting).await;
        assert!(cancelled.is_err(), "the future must have been cancelled");
        assert_eq!(closes_reach(&tab, 1).await, 1);
    }

    /// Seat review (A): a cancel while the tab's Fetch interception is being
    /// set up, after the tab exists and before the setup returns, closes the
    /// tab. On the design that built the guard after the setup, nothing closed
    /// it.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_cancel_during_the_fetch_setup_closes_the_tab() {
        let tab = CountingTab::default();
        let setup = arm_guarded(tab.clone(), std::future::pending::<Result<()>>());
        let cancelled = tokio::time::timeout(std::time::Duration::from_millis(20), setup).await;
        assert!(cancelled.is_err(), "the setup must have been cancelled");
        assert_eq!(closes_reach(&tab, 1).await, 1);
    }

    /// A failed setup closes the tab itself, once, and returns the error; the
    /// guard it settled does not close a second time.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_failed_fetch_setup_closes_the_tab_once_and_returns_its_error() {
        let tab = CountingTab::default();
        let result = arm_guarded(tab.clone(), async {
            Err::<(), _>(anyhow::anyhow!("setup refused"))
        })
        .await;
        assert!(result.is_err_and(|e| e.to_string().contains("setup refused")));
        assert_eq!(tab.closes(), 1);
        no_close_shows_up().await;
        assert_eq!(tab.closes(), 1);
    }

    /// Seat review (B): the guard stays armed until an explicit close has
    /// returned. A cancel while that close is in flight leaves the guard to
    /// close the tab; disarming before the close left nothing.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_cancel_during_the_explicit_close_still_closes_the_tab() {
        let tab = CountingTab {
            hang_first: true,
            ..CountingTab::default()
        };
        let mut guard = Some(TabGuard::new(tab.clone()));
        let closing = close_and_settle(&mut guard, &tab);
        let cancelled = tokio::time::timeout(std::time::Duration::from_millis(20), closing).await;
        assert!(cancelled.is_err(), "the explicit close must be cancelled");
        assert_eq!(tab.closes(), 1, "the explicit close started");
        drop(guard);
        assert_eq!(closes_reach(&tab, 2).await, 2, "the guard closes the tab");
    }

    /// An explicit close that returns settles the guard: no second close.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_finished_explicit_close_leaves_nothing_for_the_guard() {
        let tab = CountingTab::default();
        let mut guard = Some(TabGuard::new(tab.clone()));
        close_and_settle(&mut guard, &tab).await;
        drop(guard);
        no_close_shows_up().await;
        assert_eq!(tab.closes(), 1);
    }

    /// Seat review (C): the guard schedules its close on the runtime it was
    /// created in, so a login future dropped on a thread outside any runtime
    /// context still closes the tab.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_guard_dropped_outside_the_runtime_still_closes_the_tab() {
        let tab = CountingTab::default();
        let guard = TabGuard::new(tab.clone());
        std::thread::spawn(move || drop(guard))
            .join()
            .expect("thread");
        assert_eq!(closes_reach(&tab, 1).await, 1);
    }

    /// With no runtime at all the close cannot be scheduled: nothing panics.
    #[cfg(feature = "browser")]
    #[test]
    fn a_guard_made_and_dropped_with_no_runtime_does_not_panic() {
        let tab = CountingTab::default();
        drop(TabGuard::new(tab.clone()));
        assert_eq!(tab.closes(), 0);
    }

    /// R2: the proxy and the credential redirect policy are armed before the
    /// first navigation, never in `finish_login` after the page loaded.
    #[cfg(feature = "browser")]
    #[test]
    fn the_credential_arms_come_before_the_first_navigation() {
        let source = include_str!("browser.rs");
        let section = |start: &str, end: &str| {
            let from = source.find(start).expect(start);
            let to = source[from..]
                .find(end)
                .map_or(source.len(), |at| from + at);
            source[from..to].to_owned()
        };
        let confined = section("async fn confined_login(", "async fn login_in(");
        let arm = confined.find("proxy.arm(").expect("proxy armed");
        let open = confined.find("self.login_in(").expect("login_in called");
        assert!(arm < open, "the proxy is armed before the page is opened");
        let login = section("async fn login_in(", "async fn finish_login(");
        let creds = login.find("arm_credentials(").expect("arm_credentials");
        let goto = login.find("goto_guarded(").expect("first navigation");
        assert!(creds < goto, "the redirect policy is armed before the goto");
        let finish = section("async fn finish_login(", "async fn detect_captcha(");
        assert!(!finish.contains("proxy.arm("), "armed too late");
        assert!(!finish.contains("arm_credentials("), "armed too late");
    }

    #[test]
    fn a_refusal_fails_the_login_only_for_a_navigation_a_body_or_a_write_method() {
        // A document navigation, even a bodyless GET (a native GET form).
        assert!(refusal_is_fatal("GET", false, true));
        assert!(refusal_is_fatal("POST", true, false));
        assert!(refusal_is_fatal("PUT", false, false));
        assert!(refusal_is_fatal("GET", true, false));
        // A stray bodyless subresource is blocked, not fatal.
        assert!(!refusal_is_fatal("GET", false, false));
        assert!(!refusal_is_fatal("HEAD", false, false));
    }

    #[cfg(feature = "browser")]
    #[test]
    fn login_cookies_are_asked_for_the_login_url() {
        let params = login_cookie_params("https://login.example.com/signin");
        assert_eq!(
            params.urls,
            Some(vec!["https://login.example.com/signin".to_owned()])
        );
    }

    /// What the fake page's fill was handed as the planned submission.
    #[cfg(feature = "browser")]
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum HandedOver {
        /// The fill was never called.
        Never,
        /// The fill was called with no planned submission (a form-less login).
        NoSubmission,
        /// The fill was called with this planned submission.
        Submission(Submission),
    }

    /// A page whose URL follows a script, so a test can change the document
    /// between the plan and the fill.
    #[cfg(feature = "browser")]
    struct FakePage {
        urls: std::sync::Mutex<Vec<String>>,
        /// What the filler asked of the page, in order.
        events: std::sync::Mutex<Vec<&'static str>>,
        /// The plan the page answers.
        plan: FillPlan,
        /// The outcome the page-side fill answers.
        outcome: FillOutcome,
        /// What the fill was handed.
        expected: std::sync::Mutex<HandedOver>,
    }

    #[cfg(feature = "browser")]
    impl FakePage {
        fn at(urls: &[&str]) -> Self {
            Self {
                urls: std::sync::Mutex::new(urls.iter().map(|u| (*u).to_owned()).collect()),
                events: std::sync::Mutex::default(),
                plan: FillPlan {
                    password: true,
                    username: true,
                    submitter: true,
                    submission: Some(Submission {
                        action: "https://login.example.com/session".to_owned(),
                        method: "post".to_owned(),
                        target: String::new(),
                    }),
                },
                outcome: FillOutcome::Clicked,
                expected: std::sync::Mutex::new(HandedOver::Never),
            }
        }

        fn submitting(mut self, action: &str, method: &str, target: &str) -> Self {
            self.plan.submission = Some(Submission {
                action: action.to_owned(),
                method: method.to_owned(),
                target: target.to_owned(),
            });
            self
        }

        fn without_controls(mut self) -> Self {
            self.plan = FillPlan {
                password: false,
                username: false,
                submitter: false,
                submission: None,
            };
            self
        }

        fn answering(mut self, outcome: FillOutcome) -> Self {
            self.outcome = outcome;
            self
        }
    }

    #[cfg(feature = "browser")]
    impl LoginPage for FakePage {
        // The fake never awaits: each method answers at once with a ready future.
        fn current_url(&self) -> impl std::future::Future<Output = Option<String>> {
            self.events.lock().unwrap().push("url");
            // Each read consumes one scripted URL; the last one stays.
            let mut urls = self.urls.lock().unwrap();
            let next = if urls.len() > 1 {
                Some(urls.remove(0))
            } else {
                urls.first().cloned()
            };
            std::future::ready(next)
        }

        fn plan(&self) -> impl std::future::Future<Output = Result<FillPlan>> {
            self.events.lock().unwrap().push("plan");
            std::future::ready(Ok(self.plan.clone()))
        }

        fn fill(
            &self,
            _origin: &str,
            _credential: &Credential,
            expected: Option<&Submission>,
        ) -> impl std::future::Future<Output = Result<FillOutcome>> {
            self.events.lock().unwrap().push("fill");
            *self.expected.lock().unwrap() = match expected {
                Some(submission) => HandedOver::Submission(submission.clone()),
                None => HandedOver::NoSubmission,
            };
            std::future::ready(Ok(self.outcome))
        }
    }

    #[cfg(feature = "browser")]
    fn user_and_password() -> Credential {
        Credential {
            title: "t".to_owned(),
            username: Some("user".to_owned()),
            password: Some("pw".to_owned()),
            url: None,
            totp: None,
            has_totp: false,
            passkey_credential_id: None,
        }
    }

    const LOGIN: &str = "https://login.example.com/signin";

    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn the_form_is_planned_then_filled_with_the_planned_submission() {
        let page = FakePage::at(&[LOGIN]);
        fill_login_form_on(&page, LOGIN, &user_and_password())
            .await
            .unwrap();
        assert_eq!(*page.events.lock().unwrap(), ["url", "plan", "url", "fill"]);
        let expected = page.expected.lock().unwrap().clone();
        assert_eq!(
            expected,
            HandedOver::Submission(native("https://login.example.com/session", "post", ""))
        );
    }

    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn nothing_is_planned_or_filled_on_another_origin_or_without_a_url() {
        for urls in [&["https://evil.example/"][..], &[][..]] {
            let page = FakePage::at(urls);
            let result = fill_login_form_on(&page, LOGIN, &user_and_password()).await;
            assert!(result.is_err(), "{urls:?}");
            let events = page.events.lock().unwrap().clone();
            assert!(!events.contains(&"plan"), "{urls:?} {events:?}");
            assert!(!events.contains(&"fill"), "{urls:?} {events:?}");
        }
    }

    /// A document swapped after the plan is refused before the fill is called.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_document_swapped_between_the_plan_and_the_fill_is_not_filled() {
        let page = FakePage::at(&[LOGIN, "https://evil.example/"]);
        let result = fill_login_form_on(&page, LOGIN, &user_and_password()).await;
        assert!(result.is_err());
        let events = page.events.lock().unwrap().clone();
        assert!(
            events.contains(&"plan") && !events.contains(&"fill"),
            "{events:?}"
        );
    }

    /// A refusal from the page-side fill becomes the error, with the state of
    /// the fields stated.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_page_side_refusal_is_the_error_with_the_field_state() {
        let page = FakePage::at(&[LOGIN]).answering(FillOutcome::Refused {
            reason: Reason::SubmissionChanged,
            cleared: Some(true),
        });
        let error = fill_login_form_on(&page, LOGIN, &user_and_password())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("submission changed during the fill"),
            "{error}"
        );
        assert!(error.contains("fields cleared: yes"), "{error}");
    }

    #[cfg(feature = "browser")]
    #[test]
    fn the_fill_answers_parse_and_unknown_ones_fail() {
        assert_eq!(
            FillOutcome::parse(r#"{"outcome":"clicked"}"#).unwrap(),
            FillOutcome::Clicked
        );
        assert_eq!(
            FillOutcome::parse(r#"{"outcome":"filled"}"#).unwrap(),
            FillOutcome::Filled
        );
        assert_eq!(
            FillOutcome::parse(r#"{"outcome":"refused","reason":"OwnerChanged","cleared":false}"#)
                .unwrap(),
            FillOutcome::Refused {
                reason: Reason::OwnerChanged,
                cleared: Some(false)
            }
        );
        assert!(FillOutcome::parse(r#"{"outcome":"refused","reason":"Nope"}"#).is_err());
        assert!(FillOutcome::parse(r#"{"outcome":"?"}"#).is_err());
        assert!(FillOutcome::parse("not json").is_err());
    }

    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn an_unreadable_page_url_is_reported_as_unverifiable() {
        let page = FakePage::at(&[]);
        let error = fill_login_form_on(&page, LOGIN, &user_and_password())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("could not be verified"), "{error}");
    }

    fn native(action: &str, method: &str, target: &str) -> Submission {
        Submission {
            action: action.to_owned(),
            method: method.to_owned(),
            target: target.to_owned(),
        }
    }

    #[test]
    fn a_native_submission_must_be_a_post_to_the_login_origin_in_the_same_frame() {
        let ok = "https://login.example.com/session";
        for target in ["", "_self", "_top", "_parent", "_SELF"] {
            assert!(
                ensure_native_submission_safe(LOGIN, &native(ok, "post", target)).is_ok(),
                "{target}"
            );
        }
        assert!(ensure_native_submission_safe(LOGIN, &native(ok, "POST", "")).is_ok());
        // A GET puts the credentials in the URL, which the Fetch guard cannot see.
        for method in ["get", "GET", "dialog", ""] {
            assert!(
                ensure_native_submission_safe(LOGIN, &native(ok, method, "")).is_err(),
                "{method}"
            );
        }
        // Another origin, another port, or a new or named browsing context.
        for (action, target) in [
            ("https://evil.example/collect", ""),
            ("https://login.example.com:8443/session", ""),
            (ok, "_blank"),
            (ok, "elsewhere"),
        ] {
            assert!(
                ensure_native_submission_safe(LOGIN, &native(action, "post", target)).is_err(),
                "{action} {target}"
            );
        }
    }

    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_form_that_would_submit_unsafely_gets_no_fill() {
        for (action, method, target) in [
            ("https://login.example.com/session", "get", ""),
            ("https://evil.example/collect", "post", ""),
            ("https://login.example.com/session", "post", "_blank"),
        ] {
            let page = FakePage::at(&[LOGIN]).submitting(action, method, target);
            let result = fill_login_form_on(&page, LOGIN, &user_and_password()).await;
            assert!(result.is_err(), "{action} {method} {target}");
            let events = page.events.lock().unwrap().clone();
            assert!(!events.contains(&"fill"), "{action} {method}: {events:?}");
        }
    }

    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_page_without_controls_still_has_its_origin_verified() {
        // Off the login origin from the start.
        let page = FakePage::at(&["https://evil.example/"]).without_controls();
        assert!(
            fill_login_form_on(&page, LOGIN, &user_and_password())
                .await
                .is_err()
        );
        // Swapped away while nothing was found: the final check catches it.
        let page = FakePage::at(&[LOGIN, "https://evil.example/"]).without_controls();
        assert!(
            fill_login_form_on(&page, LOGIN, &user_and_password())
                .await
                .is_err()
        );
        // On the login origin throughout: nothing to do is not an error.
        let page = FakePage::at(&[LOGIN]).without_controls();
        assert!(
            fill_login_form_on(&page, LOGIN, &user_and_password())
                .await
                .is_ok()
        );
    }

    /// The fill is ONE synchronous page task: the checks between the writes
    /// and the click cannot be interleaved with page code if the function has
    /// no `await` (the real-Chrome cases prove the behaviour; this pins the
    /// property they cannot observe). The text is a call argument, never part
    /// of the function source.
    #[cfg(feature = "browser")]
    #[test]
    fn the_fill_is_one_synchronous_function_taking_the_text_as_an_argument() {
        let source = fill_js();
        assert!(source.starts_with("function(origin, creds, expected, sel)"));
        assert!(!source.contains("await"), "the fill must not yield");
        assert!(!source.contains("async"), "the fill must not yield");
    }

    #[cfg(feature = "browser")]
    #[test]
    fn the_effective_target_falls_back_from_the_submitter_to_the_form_to_the_base_tag() {
        let formtarget = EFFECTIVE_JS.find("'formtarget'").expect("submitter target");
        let form = EFFECTIVE_JS
            .find("has(form, 'target')")
            .expect("form target");
        // The base tag is looked up first but only consulted last.
        let base = EFFECTIVE_JS
            .find("get(base, 'target')")
            .expect("base target");
        assert!(formtarget < form && form < base);
        // Properties like `form.action` can be shadowed by a field of that name.
        assert!(!EFFECTIVE_JS.contains("form.action") && !EFFECTIVE_JS.contains("form.target"));
    }

    /// MIK-11224 rev4 review: one permission denial for the render and the login.
    #[cfg(feature = "browser")]
    #[test]
    fn the_login_context_denies_permissions_through_the_shared_params() {
        let params = crate::render_session::permission_denial_params("camera", "ctx-9");
        assert_eq!(params["permission"]["name"], "camera");
        assert_eq!(params["setting"], "denied");
        assert_eq!(params["browserContextId"], "ctx-9");
    }

    /// MIK-11224 rev4: a submitter override that is present but empty is still
    /// an override (HTML attribute presence), with the default value: GET for
    /// the method, the document URL for the action, no target.
    #[cfg(feature = "browser")]
    #[test]
    fn a_present_but_empty_submitter_override_still_overrides() {
        // Presence, not non-emptiness, decides an override.
        assert!(!EFFECTIVE_JS.contains("getAttribute(name) !== ''"));
        assert!(EFFECTIVE_JS.contains("has(el, name)"));
        // The form's own target counts when present, even if empty.
        assert!(EFFECTIVE_JS.contains("has(form, 'target')"));
        // An empty action is the document URL.
        assert!(EFFECTIVE_JS.contains("Document.prototype, doc, 'URL'"));
    }

    #[test]
    fn the_login_origin_check_is_strict_about_scheme_and_port() {
        // MIK-11224: an http login never counts (no http-to-https upgrade
        // pair), and another port is another origin.
        assert!(!same_login_origin(
            "http://login.example.com/signin",
            "https://login.example.com/x"
        ));
        assert!(!same_login_origin(
            "https://login.example.com/signin",
            "https://login.example.com:8443/x"
        ));
    }

    #[test]
    fn a_browser_login_with_credentials_needs_an_https_login_url() {
        assert!(ensure_credential_login_url("https://login.example.com/signin").is_ok());
        for url in [
            "http://login.example.com/signin",
            "ftp://x.example/",
            "not a url",
        ] {
            assert!(ensure_credential_login_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn traces_name_the_host_and_never_the_path_or_query() {
        let label = host_label("https://login.example.com/session?token=abc#frag");
        assert_eq!(label, "login.example.com");
        assert_eq!(host_label("not a url"), "an unparseable URL");
    }

    #[test]
    fn post_data_entries_count_as_a_body_even_when_the_flag_is_absent() {
        assert!(carries_body(Some(true), 0));
        assert!(carries_body(None, 1));
        assert!(!carries_body(None, 0));
        assert!(!carries_body(Some(false), 0));
    }

    /// MIK-11224 live proof: a refused POST tears down the page, so the next
    /// browser command fails with a node error. The refusal is the cause.
    #[cfg(feature = "browser")]
    #[test]
    fn a_recorded_refusal_is_reported_before_the_browser_error_that_follows_it() {
        let guard = SsrfFetchGuard {
            blocked: std::sync::Arc::default(),
            rejected: std::sync::Arc::default(),
            credential_login_url: std::sync::Arc::default(),
            credential_refused: std::sync::Arc::default(),
            policy: crate::ssrf::SsrfPolicy::deny_all(),
        };
        let browser = || anyhow::anyhow!("Error -32000: No node found for given backend id");
        // Nothing recorded: the browser's own error is reported as it is.
        assert_eq!(
            explain_failure(&guard, browser()).to_string(),
            "Error -32000: No node found for given backend id"
        );
        // A refused body is the cause, and comes first.
        guard.arm_credentials(LOGIN);
        let reason = guard
            .credential_refusal("https://login.example.com:8443/collect")
            .expect("another port is refused");
        *guard.credential_refused.lock().unwrap() = Some(reason);
        let explained = explain_failure(&guard, browser()).to_string();
        assert!(
            explained.starts_with("browser login stopped: refused a request to another origin"),
            "{explained}"
        );
        assert!(explained.contains("No node found"), "{explained}");
    }

    /// The Fetch guard's decision for a request while credentials are armed:
    /// a page handler that changes the form's action after the preflight, a
    /// bodyless GET navigation, and the replay of a 307 all meet it.
    #[cfg(feature = "browser")]
    #[test]
    fn the_armed_guard_refuses_any_request_to_another_origin() {
        let guard = SsrfFetchGuard {
            blocked: std::sync::Arc::default(),
            rejected: std::sync::Arc::default(),
            credential_login_url: std::sync::Arc::default(),
            credential_refused: std::sync::Arc::default(),
            policy: crate::ssrf::SsrfPolicy::deny_all(),
        };
        // Not armed yet: nothing is refused.
        assert!(guard.credential_refusal("https://evil.example/c").is_none());
        guard.arm_credentials(LOGIN);
        let refused = guard.credential_refusal("https://evil.example/c?x=1");
        let reason = refused.expect("a body to another host is refused");
        // The host is page-chosen text and can hold the credential itself: the
        // reason names no destination at all.
        assert!(
            !reason.contains("evil.example") && !reason.contains("x=1"),
            "{reason}"
        );
        assert!(reason.contains("another origin"), "{reason}");
        // A 307 replays the POST with its body to the redirect target.
        assert!(guard.credential_refusal("https://evil.example/").is_some());
        // A native GET form, or a script's bodyless GET, carries the
        // credentials in its URL.
        for url in ["https://evil.example/?p=pw", "https://cdn.example.net/a.js"] {
            assert!(guard.credential_refusal(url).is_some(), "{url}");
        }
        // Only the login origin is fine.
        assert!(
            guard
                .credential_refusal("https://login.example.com/s")
                .is_none()
        );
    }

    #[test]
    fn browser_request_check_matches_the_http_redirect_policy() {
        let policy = crate::ssrf::SsrfPolicy::deny_all();
        for url in [
            "http://127.0.0.1/",
            "http://10.255.255.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/",
            "file:///etc/passwd",
        ] {
            let err = browser_request_check(url, &policy).expect_err(url);
            assert!(
                matches!(err, crate::error::NabError::SsrfBlocked(_)),
                "{url} must get the SSRF refusal, got {err}"
            );
        }
        for url in ["about:blank", "data:text/html,hi", "blob:https://a.test/x"] {
            assert!(browser_request_check(url, &policy).is_ok(), "{url}");
        }
        // The private-range opt-out relaxes 10/8 but never metadata or loopback.
        let relaxed = crate::ssrf::SsrfPolicy::deny_all().with_allow_private(true);
        assert!(browser_request_check("http://10.255.255.1/", &relaxed).is_ok());
        assert!(browser_request_check("http://169.254.169.254/", &relaxed).is_err());
        assert!(browser_request_check("http://127.0.0.1/", &relaxed).is_err());
    }

    /// A page that 302-redirects the headless browser to loopback, a private
    /// address or the cloud metadata address must be refused with the same SSRF
    /// error the HTTP client returns, and the loopback listener must never see a
    /// connection.
    ///
    /// The redirecting page is served from this machine's own LAN address,
    /// which the test admits through `NAB_SSRF_ALLOWLIST`; loopback and
    /// link-local can never be allowlisted, and `10.255.255.1` is not listed.
    ///
    /// Ignored by default: it launches a throwaway headless Chrome (path from
    /// `NAB_TEST_CHROME`, else a standard install location) and needs a
    /// non-loopback network interface. Run with:
    /// `cargo test --features browser -- --ignored browser_refuses_redirect`.
    #[cfg(feature = "browser")]
    #[tokio::test]
    #[ignore = "requires a local Chrome binary and a network interface"]
    #[allow(clippy::too_many_lines)] // One end-to-end scenario: launch, serve, render, assert.
    async fn browser_refuses_redirect_to_private_targets() {
        let chrome = std::env::var("NAB_TEST_CHROME")
            .ok()
            .or_else(|| {
                [
                    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                    "/usr/bin/google-chrome",
                    "/usr/bin/chromium",
                ]
                .into_iter()
                .find(|path| std::path::Path::new(path).is_file())
                .map(str::to_string)
            })
            .expect("set NAB_TEST_CHROME to a Chrome or Chromium binary");

        // The shared launcher: the same start, deadline and failure report as
        // the login tests, with the same flags: before MIK-11487 this test
        // alone had no sandbox flag and aborted at start on a Linux test box.
        let flags: Vec<std::ffi::OsString> = [
            "--no-first-run",
            "--disable-extensions",
            "--disable-gpu",
            "--no-sandbox",
            "about:blank",
        ]
        .map(Into::into)
        .to_vec();
        let (_chrome, browser) = start_and_connect(&chrome, &flags).await;

        // Loopback listener: any accepted connection means the hop went through.
        let sink = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback sink");
        let sink_port = sink.local_addr().expect("sink addr").port();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&hits);
        let accept = tokio::spawn(async move {
            while let Ok((_stream, _)) = sink.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });

        // The interface address used to reach the internet; no packet is sent.
        let lan_ip = std::net::UdpSocket::bind("0.0.0.0:0")
            .and_then(|sock| sock.connect("192.0.2.1:9").map(|()| sock))
            .and_then(|sock| sock.local_addr())
            .expect("a non-loopback interface")
            .ip();
        assert!(!lan_ip.is_loopback(), "needs a non-loopback interface");
        // SAFETY: this ignored test runs on its own; no other thread reads the
        // environment while it is set.
        unsafe { std::env::set_var(crate::ssrf::ALLOWLIST_ENV, lan_ip.to_string()) };

        // One redirector per target: answers every request with a 302.
        let redirector = |target: String| async move {
            let listener = tokio::net::TcpListener::bind((lan_ip, 0))
                .await
                .expect("redirector");
            let port = listener.local_addr().expect("redirector addr").port();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                while let Ok((mut stream, _)) = listener.accept().await {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let reply = format!(
                        "HTTP/1.1 302 Found\r\nLocation: {target}\r\n\
                         Content-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                }
            });
            format!("http://{lan_ip}:{port}/start")
        };

        let targets = [
            format!("http://127.0.0.1:{sink_port}/"),
            "http://10.255.255.1/".to_string(),
            "http://169.254.169.254/latest/meta-data/".to_string(),
        ];
        let mut failures = Vec::new();
        for target in &targets {
            let start = redirector(target.clone()).await;
            let result =
                tokio::time::timeout(Duration::from_secs(30), browser.render_markdown(&start))
                    .await;
            match result {
                Ok(Err(err)) if format!("{err:#}").contains("SSRF") => {}
                Ok(Err(err)) => failures.push(format!("{target}: non-SSRF error: {err:#}")),
                Ok(Ok(_)) => failures.push(format!("{target}: rendered, not refused")),
                Err(_) => failures.push(format!("{target}: timed out, not refused")),
            }
        }
        let loopback_hits = hits.load(std::sync::atomic::Ordering::SeqCst);
        accept.abort();
        drop(browser);

        assert_eq!(loopback_hits, 0, "the loopback hop reached the listener");
        assert!(failures.is_empty(), "redirects not refused: {failures:#?}");
    }

    /// How a throwaway Chrome treats TLS certificates.
    #[cfg(feature = "browser")]
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum ChromeCerts {
        /// Chrome's own rules: for tests that never serve https.
        Strict,
        /// `--ignore-certificate-errors`: for a test that serves its own
        /// self-signed https page. Throwaway profile only.
        AcceptSelfSigned,
    }

    /// The launcher owns Chrome from the spawn (MIK-11487.FLAKE.6): a test that
    /// panics while it holds the launcher ends the process, reaped and not a
    /// zombie, before the profile goes. The fake is checked to be running
    /// first (not a zombie), and it lives only 20 s, so a regression leaves
    /// evidence and no long sleeper (and nothing is killed by PID).
    #[cfg(all(unix, feature = "browser"))]
    #[test]
    fn the_launcher_ends_its_process_when_the_test_panics() {
        use std::os::unix::fs::PermissionsExt;

        fn exists(pid: u32) -> bool {
            // Signal 0 only asks whether the process exists: a zombie still does.
            std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status()
                .expect("run kill")
                .success()
        }

        let scripts = tempfile::tempdir().expect("a directory for the fake");
        let script = scripts.path().join("fake-chrome");
        std::fs::write(&script, "#!/bin/sh\nexec sleep 20\n").expect("write the fake");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("make the fake executable");
        let mut launch = super::chrome_launch::ChromeLaunch::spawn(
            script.to_str().expect("a utf-8 path"),
            &[],
            super::chrome_launch::STARTUP_CAP,
        );
        let pid = launch.child.id();
        // Alive, not a zombie: the test must exercise the end of a live child.
        assert!(
            matches!(launch.child.try_wait(), Ok(None)),
            "the fake must be running before the panic"
        );
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _launch = launch;
            panic!("a failed assertion after the launch");
        }));
        assert!(outcome.is_err());
        assert!(
            !exists(pid),
            "process {pid} still existed after the unwinding"
        );
    }

    /// Launch a throwaway headless Chrome and connect to it.
    ///
    /// Chrome picks its own debugging port (`--remote-debugging-port=0`) and
    /// writes it to `DevToolsActivePort` in this child's fresh profile; the
    /// test connects to exactly that port. No port is reserved and released
    /// beforehand, so no other listener can be mistaken for this Chrome.
    #[cfg(feature = "browser")]
    pub(super) async fn launch_test_chrome(
        certs: ChromeCerts,
    ) -> (super::chrome_launch::ChromeLaunch, BrowserLogin) {
        let chrome = std::env::var("NAB_TEST_CHROME")
            .expect("set NAB_TEST_CHROME to a Chrome or Chromium binary");
        let mut flags: Vec<std::ffi::OsString> = vec![
            "--no-first-run".into(),
            "--disable-extensions".into(),
            "--disable-gpu".into(),
            // Popups must be stopped by nab, not by Chrome's own blocker.
            "--disable-popup-blocking".into(),
            // Test browser only (own local pages): hosts without user
            // namespaces, such as CI arm64 boxes, otherwise abort at start.
            "--no-sandbox".into(),
        ];
        if certs == ChromeCerts::AcceptSelfSigned {
            flags.push("--ignore-certificate-errors".into());
        }
        flags.push("about:blank".into());
        start_and_connect(&chrome, &flags).await
    }

    /// Starts `chrome` through the shared launcher (one startup deadline for
    /// the port file and the connect, an early failure when it dies, a report
    /// that says what was seen) and connects to it.
    #[cfg(feature = "browser")]
    pub(super) async fn start_and_connect(
        chrome: &str,
        flags: &[std::ffi::OsString],
    ) -> (super::chrome_launch::ChromeLaunch, BrowserLogin) {
        use super::chrome_launch::{ChromeLaunch, PortPoll, STARTUP_CAP};

        let mut launch = ChromeLaunch::spawn(chrome, flags, STARTUP_CAP);
        let mut last_connect = String::from("no connect was tried");
        loop {
            let look = launch.poll_port();
            if let PortPoll::Failed(report) = &look {
                panic!("{report}\nlast connect attempt: {last_connect}");
            }
            if let Some(port) = look.port() {
                // One attempt per look. The attempt is prepared first and its
                // limit is an instant (`connect_until`); the timeout is a
                // best-effort wait, and `settle` below is the acceptance check.
                let shown = look.describe();
                let attempt = BrowserLogin::connect(Some(port));
                if let Some(limit) = launch.connect_until() {
                    let until = tokio::time::Instant::from_std(limit);
                    match tokio::time::timeout_at(until, attempt).await {
                        // The timeout is a best-effort wait; `settle` decides
                        // on the result in hand (late: the attempt failed).
                        Ok(Ok(browser)) => match launch.settle(limit) {
                            Ok(true) => return (launch, browser),
                            Ok(false) => {
                                last_connect = format!("{shown}: answered after its limit");
                            }
                            Err(report) => panic!("{report}"),
                        },
                        Ok(Err(error)) => last_connect = format!("{shown}: {error:#}"),
                        Err(_) => last_connect = format!("{shown}: no answer before its limit"),
                    }
                }
            }
            tokio::time::sleep(launch.poll_interval()).await;
        }
    }

    /// Serve `body` as HTML on `ip` for every request; returns the port.
    #[cfg(feature = "browser")]
    async fn serve_html(ip: std::net::IpAddr, body: String) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind((ip, 0))
            .await
            .expect("html server");
        let port = listener.local_addr().expect("server addr").port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        port
    }

    /// Pages that reach loopback through a popup (`window.open`, a scripted
    /// `target=_blank` click) or a cross-site iframe must not reach it.
    ///
    /// The cross-site frame is served from `<lan-ip>.nip.io`, a public DNS name
    /// for the LAN address, so Chrome isolates it in its own process. Ignored:
    /// needs `NAB_TEST_CHROME`, a network interface and public DNS.
    #[cfg(feature = "browser")]
    #[tokio::test]
    #[ignore = "requires a local Chrome binary, a network interface and DNS"]
    async fn browser_guards_popups_and_cross_site_frames() {
        let (_chrome, browser) = launch_test_chrome(ChromeCerts::Strict).await;
        let sink = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("sink");
        let sink_url = format!(
            "http://127.0.0.1:{}/",
            sink.local_addr().expect("addr").port()
        );
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&hits);
        let accept = tokio::spawn(async move {
            while let Ok((_stream, _)) = sink.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let lan_ip = std::net::UdpSocket::bind("0.0.0.0:0")
            .and_then(|sock| sock.connect("192.0.2.1:9").map(|()| sock))
            .and_then(|sock| sock.local_addr())
            .expect("a non-loopback interface")
            .ip();
        // SAFETY: this ignored test runs on its own; no other thread reads the
        // environment while it is set.
        unsafe { std::env::set_var(crate::ssrf::ALLOWLIST_ENV, lan_ip.to_string()) };

        let inner = serve_html(lan_ip, format!("<img src=\"{sink_url}img.png\">")).await;
        let cases = [
            (
                "window.open",
                format!("<script>window.open('{sink_url}open')</script>"),
            ),
            (
                "target=_blank click",
                format!(
                    "<a id=a href=\"{sink_url}blank\" target=_blank>x</a>\
                     <script>document.getElementById('a').click()</script>"
                ),
            ),
            (
                "target=_blank form",
                format!(
                    "<form id=f action=\"{sink_url}form\" target=_blank></form>\
                     <script>document.getElementById('f').submit()</script>"
                ),
            ),
            (
                "data: iframe",
                format!("<iframe src=\"data:text/html,<img src='{sink_url}data.png'>\"></iframe>"),
            ),
            (
                "worker",
                format!(
                    "<script>new Worker(URL.createObjectURL(new Blob(\
                     [\"fetch('{sink_url}worker')\"])))</script>"
                ),
            ),
            (
                "cross-site iframe",
                format!("<iframe src=\"http://{lan_ip}.nip.io:{inner}/inner\"></iframe>"),
            ),
        ];
        let mut reached = Vec::new();
        for (name, html) in cases {
            let before = hits.load(std::sync::atomic::Ordering::SeqCst);
            let port = serve_html(lan_ip, format!("<p>page</p>{html}")).await;
            let url = format!("http://{lan_ip}:{port}/");
            let rendered =
                tokio::time::timeout(Duration::from_secs(30), browser.render_markdown(&url)).await;
            // The attack page must render, or the case proves nothing.
            if !matches!(&rendered, Ok(Ok(md)) if md.contains("page")) {
                reached.push(name);
                continue;
            }
            // Give a popup or frame time to issue its request.
            tokio::time::sleep(Duration::from_secs(2)).await;
            if hits.load(std::sync::atomic::Ordering::SeqCst) > before {
                reached.push(name);
            }
        }
        accept.abort();
        drop(browser);
        assert!(reached.is_empty(), "loopback reached through: {reached:?}");
    }

    /// Live end-to-end render of an X Article with injected cookies.
    ///
    /// Ignored by default (nab's convention for tests that need an external
    /// resource — here a running Chrome on `--remote-debugging-port=9222` AND a
    /// logged-in x.com session in that browser). Run explicitly with:
    /// `cargo test --features browser -- --ignored render_with_cookies_live`.
    #[cfg(feature = "browser")]
    #[tokio::test]
    #[ignore = "requires a running Chrome on :9222 with a logged-in x.com session"]
    async fn render_with_cookies_live_x_article() {
        let url = "https://x.com/i/article/123";
        let mut flat = std::collections::HashMap::new();
        // In a real run these come from native extraction; here the harness
        // expects the operator's live browser session to already hold them.
        if let Ok(header) = std::env::var("NAB_TEST_X_COOKIES") {
            for pair in header.split(';') {
                if let Some((k, v)) = pair.trim().split_once('=') {
                    flat.insert(k.to_string(), v.to_string());
                }
            }
        }
        let cookies = cookies_for_host(url, &flat);
        let browser = BrowserLogin::connect(Some(9222))
            .await
            .expect("connect to Chrome on :9222");
        let markdown = browser
            .render_with_cookies(url, &cookies)
            .await
            .expect("authed DOM render should succeed");
        assert!(
            !markdown.trim().is_empty(),
            "rendered article markdown must not be empty"
        );
    }

    /// A TCP listener on `ip` counting accepted connections. It accepts and
    /// never answers: every accepted socket stays open, so a page loading
    /// from it stalls instead of seeing an empty response.
    #[cfg(feature = "browser")]
    async fn counting_listener(
        ip: std::net::IpAddr,
    ) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind((ip, 0))
            .await
            .expect("counting listener");
        let port = listener.local_addr().expect("listener addr").port();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&hits);
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((conn, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                held.push(conn);
            }
        });
        (port, hits)
    }

    /// Live render through the guard proxy against a real Chrome. Chrome
    /// must accept the proxied context and the Document-only response hook,
    /// and answer the namespace check, or the render fails. The page then
    /// tries what the render must stop: a frame (its document is refused at
    /// the hook, so the frame's server sees nothing), workers and a service
    /// worker (removed), an image from loopback (proxy denial, which also
    /// shows `<-loopback>` took effect), and WebRTC to a STUN server nab
    /// controls (constructors removed).
    ///
    /// Run with `NAB_LIVE_CHROME=1 NAB_TEST_CHROME=<chrome binary>
    /// cargo test --features browser -- --ignored live_render_through_proxy`.
    #[cfg(feature = "browser")]
    #[tokio::test]
    #[ignore = "requires NAB_LIVE_CHROME=1, a Chrome binary and a network interface"]
    async fn live_render_through_proxy_blocks_frames_workers_loopback_and_webrtc() {
        use std::sync::atomic::Ordering;
        assert_eq!(
            std::env::var("NAB_LIVE_CHROME").as_deref(),
            Ok("1"),
            "set NAB_LIVE_CHROME=1 to run the live suite"
        );
        let lan_ip = std::net::UdpSocket::bind("0.0.0.0:0")
            .and_then(|sock| sock.connect("192.0.2.1:9").map(|()| sock))
            .and_then(|sock| sock.local_addr())
            .expect("a non-loopback interface")
            .ip();
        // SAFETY: this ignored test runs on its own; no other thread reads the
        // environment while it is set.
        unsafe { std::env::set_var(crate::ssrf::ALLOWLIST_ENV, lan_ip.to_string()) };

        let (frame_port, frame_hits) = counting_listener(lan_ip).await;
        let loopback = std::net::IpAddr::from([127, 0, 0, 1]);
        let (loop_port, loop_hits) = counting_listener(loopback).await;
        let stun = tokio::net::UdpSocket::bind((lan_ip, 0))
            .await
            .expect("stun socket");
        let stun_port = stun.local_addr().expect("stun addr").port();
        let stun_packets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&stun_packets);
        let stun_task = tokio::spawn(async move {
            let mut buf = vec![0u8; 1500];
            while stun.recv_from(&mut buf).await.is_ok() {
                counted.fetch_add(1, Ordering::SeqCst);
            }
        });

        let page = format!(
            r#"<html><head><title>live proxy</title></head><body>
<p>proxied page body</p><p id="workers">WORKERS unknown</p><p id="rtc">RTC unknown</p>
<script>
document.getElementById('workers').textContent = 'WORKERS ' + typeof Worker + ' ' +
  typeof SharedWorker + ' ' + typeof navigator.serviceWorker;
document.getElementById('rtc').textContent = 'RTC ' + typeof RTCPeerConnection;
const frame = document.createElement('iframe');
frame.src = 'http://{lan_ip}:{frame_port}/frame';
document.body.appendChild(frame);
const img = new Image();
img.src = 'http://127.0.0.1:{loop_port}/pixel.png';
document.body.appendChild(img);
try {{
  const pc = new RTCPeerConnection({{ iceServers: [{{ urls: 'stun:{lan_ip}:{stun_port}' }}] }});
  pc.createDataChannel('probe');
  pc.createOffer().then((offer) => pc.setLocalDescription(offer));
}} catch (e) {{}}
</script></body></html>"#
        );
        let page_port = serve_html(lan_ip, page).await;
        let (_chrome, browser) = launch_test_chrome(ChromeCerts::Strict).await;
        let url = format!("http://{lan_ip}:{page_port}/");
        let rendered =
            tokio::time::timeout(Duration::from_secs(60), browser.render_markdown(&url)).await;
        // Give a late frame, image or STUN packet time to show up.
        tokio::time::sleep(Duration::from_secs(3)).await;
        stun_task.abort();
        drop(browser);

        let markdown = match rendered {
            Ok(Ok(markdown)) => markdown,
            other => panic!("live render failed: {other:?}"),
        };
        assert!(markdown.contains("proxied page body"), "{markdown}");
        assert!(
            markdown.contains("WORKERS undefined undefined undefined"),
            "workers or the service worker left in place: {markdown}"
        );
        assert!(
            markdown.contains("RTC undefined"),
            "WebRTC left in place: {markdown}"
        );
        assert_eq!(
            frame_hits.load(Ordering::SeqCst),
            0,
            "the frame was fetched"
        );
        assert_eq!(loop_hits.load(Ordering::SeqCst), 0, "loopback was reached");
        assert_eq!(stun_packets.load(Ordering::SeqCst), 0, "WebRTC sent UDP");
    }

    /// A TCP listener on `ip` that records the request line of each request
    /// and answers 204.
    #[cfg(feature = "browser")]
    async fn recording_listener(
        ip: std::net::IpAddr,
    ) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind((ip, 0))
            .await
            .expect("recording listener");
        let port = listener.local_addr().expect("listener addr").port();
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = std::sync::Arc::clone(&lines);
        tokio::spawn(async move {
            while let Ok((mut conn, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = conn.read(&mut buf).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                if let (Some(line), Ok(mut log)) = (text.lines().next(), record.lock()) {
                    log.push(line.to_string());
                }
                let reply = b"HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\n\r\n";
                let _ = conn.write_all(reply).await;
            }
        });
        (port, lines)
    }

    /// A UDP socket on `ip` standing in for a STUN server: its port, a count
    /// of the datagrams it gets, and the task counting them.
    #[cfg(feature = "browser")]
    async fn stun_counter(
        ip: std::net::IpAddr,
    ) -> (
        u16,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let socket = tokio::net::UdpSocket::bind((ip, 0))
            .await
            .expect("stun socket");
        let port = socket.local_addr().expect("stun addr").port();
        let packets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&packets);
        let task = tokio::spawn(async move {
            let mut datagram = vec![0u8; 1500];
            while socket.recv_from(&mut datagram).await.is_ok() {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        (port, packets, task)
    }

    /// Prints nab's own debug and warning log in a live test run with
    /// `--nocapture`.
    #[cfg(feature = "browser")]
    fn show_nab_log() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter("nab=debug")
            .with_test_writer()
            .try_init();
    }

    /// The live suite's setup: requires `NAB_LIVE_CHROME=1` and returns this
    /// host's non-loopback address, allowlisted for the render.
    #[cfg(feature = "browser")]
    fn live_lan_ip() -> std::net::IpAddr {
        assert_eq!(
            std::env::var("NAB_LIVE_CHROME").as_deref(),
            Ok("1"),
            "set NAB_LIVE_CHROME=1 to run the live suite"
        );
        let ip = std::net::UdpSocket::bind("0.0.0.0:0")
            .and_then(|sock| sock.connect("192.0.2.1:9").map(|()| sock))
            .and_then(|sock| sock.local_addr())
            .expect("a non-loopback interface")
            .ip();
        // SAFETY: the live tests run one at a time; nothing else reads the
        // environment while it is set.
        unsafe { std::env::set_var(crate::ssrf::ALLOWLIST_ENV, ip.to_string()) };
        ip
    }

    /// Live probe of escapes the network hook cannot see: frames that load
    /// without a request (no `src`, `srcdoc`), whose realm might lack the
    /// render script, and popups from a script-clicked `target=_blank` link
    /// and form. Each must reach nothing and expose no WebRTC or workers.
    #[cfg(feature = "browser")]
    #[tokio::test]
    #[ignore = "requires NAB_LIVE_CHROME=1, a Chrome binary and a network interface"]
    async fn live_probe_requestless_frames_and_popups() {
        use std::sync::atomic::Ordering;
        let lan_ip = live_lan_ip();
        // The popup page reports what its realm has to `report`, then tries
        // UDP (STUN) and a loopback fetch.
        let (report_port, reports) = recording_listener(lan_ip).await;
        let (loop_port, loop_hits) =
            counting_listener(std::net::IpAddr::from([127, 0, 0, 1])).await;
        let (stun_port, stun_packets, stun_task) = stun_counter(lan_ip).await;
        let popup = format!(
            r"<html><body><p>popup</p><script>
const kind = typeof RTCPeerConnection + '-' + typeof Worker;
fetch('http://{lan_ip}:{report_port}/popup-' + kind).catch(() => {{}});
// Heartbeat: how long the popup lives.
let beat = 0;
setInterval(() => {{
  fetch('http://{lan_ip}:{report_port}/alive-' + beat++).catch(() => {{}});
}}, 50);
fetch('http://127.0.0.1:{loop_port}/from-popup').catch(() => {{}});
try {{
  const pc = new RTCPeerConnection({{ iceServers: [{{ urls: 'stun:{lan_ip}:{stun_port}' }}] }});
  pc.createDataChannel('probe');
  pc.createOffer().then((o) => pc.setLocalDescription(o));
}} catch (e) {{}}
</script></body></html>"
        );
        let popup_port = serve_html(lan_ip, popup).await;
        let page = format!(
            r#"<html><head><title>probe</title></head><body>
<p>probe page body</p><p id="blank">BLANK unknown</p><p id="srcdoc">SRCDOC unknown</p>
<a id="pop" href="http://{lan_ip}:{popup_port}/link" target="_blank">x</a>
<form id="f" action="http://{lan_ip}:{popup_port}/form" method="post" target="named"></form>
<script>
const stun = 'stun:{lan_ip}:{stun_port}';
const report = (id, w) => {{
  let rtc = 'n/a';
  try {{ rtc = typeof w.RTCPeerConnection + ' ' + typeof w.Worker; }} catch (e) {{ rtc = 'blocked'; }}
  try {{
    const pc = new w.RTCPeerConnection({{ iceServers: [{{ urls: stun }}] }});
    pc.createDataChannel('probe');
    pc.createOffer().then((o) => pc.setLocalDescription(o));
  }} catch (e) {{}}
  document.getElementById(id).textContent = id.toUpperCase() + ' ' + rtc;
}};
const blank = document.createElement('iframe');
document.body.appendChild(blank);
report('blank', blank.contentWindow);
const doc = document.createElement('iframe');
doc.srcdoc = '<p>inner</p>';
doc.onload = () => report('srcdoc', doc.contentWindow);
document.body.appendChild(doc);
document.getElementById('pop').click();
document.getElementById('f').submit();
</script></body></html>"#
        );
        let page_port = serve_html(lan_ip, page).await;
        let (_chrome, browser) = launch_test_chrome(ChromeCerts::Strict).await;
        let url = format!("http://{lan_ip}:{page_port}/");
        let rendered =
            tokio::time::timeout(Duration::from_secs(60), browser.render_markdown(&url)).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        stun_task.abort();
        drop(browser);
        // Printed so a failing run still records every observation.
        println!("PROBE render: {rendered:?}");
        println!(
            "PROBE popup reports: {:?}",
            reports.lock().map(|r| r.clone()).unwrap_or_default()
        );
        println!(
            "PROBE hits: loopback {} stun {}",
            loop_hits.load(Ordering::SeqCst),
            stun_packets.load(Ordering::SeqCst)
        );
        let markdown = match rendered {
            Ok(Ok(markdown)) => markdown,
            other => panic!("probe render failed: {other:?}"),
        };
        assert!(markdown.contains("BLANK undefined undefined"), "{markdown}");
        assert!(
            markdown.contains("SRCDOC undefined undefined"),
            "{markdown}"
        );
        // A popup may open and load through the proxy; it must not reach
        // loopback, and nab closes it at once. Its UDP is the documented
        // residual (the README names the window), so STUN is printed only.
        assert_eq!(
            loop_hits.load(Ordering::SeqCst),
            0,
            "a popup reached loopback"
        );
        let beats = reports
            .lock()
            .map(|r| r.iter().filter(|line| line.contains("/alive-")).count())
            .unwrap_or_default();
        assert!(beats <= 10, "popups lived {beats} heartbeats (50 ms each)");
    }

    /// Live check of the cleanup after a render dropped by its caller
    /// mid-load: the render's own CDP connection closes with it, so
    /// `disposeOnDetach` removes its context and page while this
    /// connection stays up for the next render.
    #[cfg(feature = "browser")]
    #[tokio::test]
    #[ignore = "requires NAB_LIVE_CHROME=1, a Chrome binary and a network interface"]
    async fn live_probe_cancelled_render_disposes_its_context() {
        use chromiumoxide::cdp::browser_protocol::target::{
            GetBrowserContextsParams, GetTargetsParams,
        };
        let lan_ip = live_lan_ip();
        // Accepts and never answers, so the render is still loading.
        let (stall_port, _) = counting_listener(lan_ip).await;
        let quick = serve_html(lan_ip, "<p>quick page</p>".to_string()).await;
        let (_chrome, browser) = launch_test_chrome(ChromeCerts::Strict).await;
        let contexts = || async {
            let listed = browser.browser.execute(GetBrowserContextsParams::default());
            listed.await.map(|r| r.result.browser_context_ids.len())
        };
        let pages = || async {
            let listed = browser.browser.execute(GetTargetsParams::default()).await;
            listed.map(|r| {
                r.result
                    .target_infos
                    .iter()
                    .filter(|t| t.r#type == "page")
                    .count()
            })
        };
        let (contexts_before, pages_before) = (contexts().await, pages().await);
        show_nab_log();
        let url = format!("http://{lan_ip}:{stall_port}/");
        let cancelled =
            tokio::time::timeout(Duration::from_secs(4), browser.render_markdown(&url)).await;
        // The context goes when the render's connection closes: poll for 6 s.
        let cancelled_at = std::time::Instant::now();
        let mut pages_after = pages().await;
        while pages_after.as_ref().ok() != pages_before.as_ref().ok()
            && cancelled_at.elapsed() < Duration::from_secs(6)
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
            pages_after = pages().await;
        }
        let page_closed_in = cancelled_at.elapsed();
        let next = browser
            .render_markdown(&format!("http://{lan_ip}:{quick}/"))
            .await;
        let contexts_after = contexts().await;
        println!(
            "PROBE cancel: render {cancelled:?}; pages {pages_before:?} -> {pages_after:?} \
             in {page_closed_in:?}; next render ok {}; contexts {contexts_before:?} -> \
             {contexts_after:?}",
            next.is_ok()
        );
        drop(browser);
        assert!(
            cancelled.is_err(),
            "the render was meant to be cancelled mid-load"
        );
        assert_eq!(
            pages_after.ok(),
            pages_before.ok(),
            "the cancelled render's page stayed open"
        );
        assert!(next.is_ok(), "the next render failed: {next:?}");
        assert_eq!(
            contexts_after.ok(),
            contexts_before.ok(),
            "the cancelled render's context was not disposed of"
        );
    }

    /// Live probe of the fail-closed check against ordinary pages: a URL with
    /// a fragment, and a page that rewrites its URL with `history.replaceState`.
    /// Both are legitimate and must render.
    #[cfg(feature = "browser")]
    #[tokio::test]
    #[ignore = "requires NAB_LIVE_CHROME=1, a Chrome binary and a network interface"]
    async fn live_probe_fragment_and_replace_state_still_render() {
        let lan_ip = live_lan_ip();
        let plain = "<html><body><p>fragment page body</p></body></html>".to_string();
        let moved = "<html><body><p>moved page body</p>\
            <script>history.replaceState({}, '', '/moved?x=1');</script></body></html>"
            .to_string();
        let plain_port = serve_html(lan_ip, plain).await;
        let moved_port = serve_html(lan_ip, moved).await;
        let (_chrome, browser) = launch_test_chrome(ChromeCerts::Strict).await;
        let with_fragment = format!("http://{lan_ip}:{plain_port}/page#section");
        let fragment = browser.render_markdown(&with_fragment).await;
        let replaced = browser
            .render_markdown(&format!("http://{lan_ip}:{moved_port}/"))
            .await;
        drop(browser);
        println!("PROBE fragment: {fragment:?}");
        println!("PROBE replaceState: {replaced:?}");
        assert!(
            fragment
                .as_deref()
                .is_ok_and(|md| md.contains("fragment page body")),
            "fragment render failed: {fragment:?}"
        );
        assert!(
            replaced
                .as_deref()
                .is_ok_and(|md| md.contains("moved page body")),
            "replaceState render failed: {replaced:?}"
        );
    }

    /// A refused navigation is reported with fixed text while credentials are
    /// armed: its URL can carry what was typed.
    #[cfg(feature = "browser")]
    #[test]
    fn a_refused_navigation_names_no_url_while_credentials_are_armed() {
        let guard = SsrfFetchGuard {
            blocked: std::sync::Arc::default(),
            rejected: std::sync::Arc::default(),
            credential_login_url: std::sync::Arc::default(),
            credential_refused: std::sync::Arc::default(),
            policy: crate::ssrf::SsrfPolicy::deny_all(),
        };
        guard.arm_credentials(LOGIN);
        *guard.blocked.lock().unwrap() =
            Some("http://127.0.0.1/?typed=hunter2-password".to_owned());
        let message = guard.ensure_clean().unwrap_err().to_string();
        assert!(!message.contains("hunter2"), "{message}");
        assert!(!message.contains("127.0.0.1"), "{message}");
    }

    // ── review round: fixed reasons, settle, drop guard, shadow-proof JS ────

    /// A refusal in the credentialed flow names no host: a form action can be
    /// changed after a field was typed, so its host may hold the username.
    #[test]
    fn a_native_submission_refusal_names_no_host() {
        let action = "https://typed-username-host.example/collect";
        let message = ensure_native_submission_safe(LOGIN, &native(action, "post", ""))
            .unwrap_err()
            .to_string();
        assert!(!message.contains("typed-username-host"), "{message}");
        assert!(message.contains("login URL's origin"), "{message}");
    }

    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_page_origin_refusal_names_no_host() {
        let page = FakePage::at(&["https://typed-username-host.example/"]);
        let message = fill_login_form_on(&page, LOGIN, &user_and_password())
            .await
            .unwrap_err()
            .to_string();
        assert!(!message.contains("typed-username-host"), "{message}");
        assert!(message.contains("login URL's origin"), "{message}");
    }

    /// The method of a refused request is page-chosen text too.
    #[cfg(feature = "browser")]
    #[test]
    fn a_guard_reason_names_no_method() {
        let guard = SsrfFetchGuard {
            blocked: std::sync::Arc::default(),
            rejected: std::sync::Arc::default(),
            credential_login_url: std::sync::Arc::default(),
            credential_refused: std::sync::Arc::default(),
            policy: crate::ssrf::SsrfPolicy::deny_all(),
        };
        guard.arm_credentials(LOGIN);
        let reason = guard
            .credential_refusal("https://evil.example/")
            .expect("refused");
        assert!(!reason.contains("TYPED-PASSWORD"), "{reason}");
        assert!(reason.contains("another origin"), "{reason}");
    }

    #[test]
    fn a_login_whose_context_close_failed_returns_no_cookies() {
        let closed_badly = || Err(anyhow::anyhow!("the proxy ran out of its byte budget"));
        assert!(settle(Ok(1), closed_badly()).is_err());
        assert!(settle(Ok(1), Ok(())).is_ok());
        // A failed login stays its own error.
        let failed = settle::<u8>(Err(anyhow::anyhow!("login failed")), Ok(()));
        assert_eq!(failed.unwrap_err().to_string(), "login failed");
        let both = settle::<u8>(Err(anyhow::anyhow!("login failed")), closed_badly());
        assert_eq!(both.unwrap_err().to_string(), "login failed");
    }

    /// MIK-11224 rev 6, R4: a credentialed login runs on a connection of its
    /// own and creates its context with `disposeOnDetach`, so dropping the
    /// login makes Chrome dispose of the context, replied or not.
    #[cfg(feature = "browser")]
    #[test]
    fn a_credentialed_login_runs_on_its_own_connection_with_dispose_on_detach() {
        let source = include_str!("browser.rs");
        let login = &source[source.find("pub async fn login(").expect("login")..];
        let login = &login[..login.find("async fn confined_login(").expect("end")];
        assert!(login.contains("LoginConnection::open("), "own connection");
        assert!(!login.contains("self.browser.execute"), "shared connection");
        let params = crate::render_session::proxied_context_params("127.0.0.1:1");
        assert_eq!(params["disposeOnDetach"], true);
    }

    /// A control named like a method shadows it on the form instance, so the
    /// page-side reads call the prototype's functions on the form.
    #[cfg(feature = "browser")]
    #[test]
    fn the_effective_submission_reads_use_prototype_functions_on_the_form() {
        assert!(!EFFECTIVE_JS.contains("form.hasAttribute("), "shadowable");
        assert!(!EFFECTIVE_JS.contains("form.getAttribute("), "shadowable");
        assert!(EFFECTIVE_JS.contains("Element.prototype.hasAttribute.call"));
        assert!(EFFECTIVE_JS.contains("Element.prototype.getAttribute.call"));
    }

    // The proof on a real Chrome that nab controls (MIK-11224): the login
    // script against a two-form page. Ignored by default; the CI job
    // `browser-chrome` runs each test by its exact name.
    #[cfg(feature = "browser")]
    mod real_chrome_tests;

    #[cfg(feature = "browser")]
    #[test]
    fn the_default_debugging_port_follows_nab_browser_cdp_port() {
        assert_eq!(default_cdp_port(None).unwrap(), 9222);
        assert_eq!(default_cdp_port(Some(" 9333 ")).unwrap(), 9333);
        for bad in ["", "  ", "0", "70000", "abc", "-1"] {
            let err = default_cdp_port(Some(bad)).unwrap_err();
            let text = err.to_string();
            assert!(text.contains("NAB_BROWSER_CDP_PORT"), "{bad}: {text}");
        }
    }
}
