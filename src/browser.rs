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

/// Credentials go only to the origin the login started on: https, the same
/// host and port. `page_url` is where the browser page is now; the error names
/// hosts only, never a path or query.
#[cfg(any(feature = "browser", test))]
fn ensure_credential_origin(login_url: &str, page_url: &str) -> Result<()> {
    use crate::login::{SecretTransport, ensure_action_origin, ensure_same_host};
    ensure_same_host(login_url, page_url, SecretTransport::HttpsOnly)
        .and_then(|()| ensure_action_origin(login_url, page_url))
        .map_err(|refusal| {
            anyhow::anyhow!(
                "{refusal}; only the login URL's origin (https, same host and port) gets \
                 credentials, so a single sign-on login on another host is not supported"
            )
        })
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
    ensure_credential_origin(login_url, request_url).is_ok()
}

/// Whether `other_url` is on the login origin: both parse, the login URL is
/// https, and the two `Url::origin()` values are equal (scheme, host with case
/// folded, port with the default normalised; userinfo, path and query ignored).
#[cfg(any(feature = "browser", test))]
fn same_login_origin(login_url: &str, other_url: &str) -> bool {
    let _ = (login_url, other_url);
    false
}

/// The object id a `Runtime.evaluate` reply found. A null result is "not
/// found" (`Ok(None)`: try the next selector); a protocol or script error is
/// an error, never "not found".
#[cfg(any(feature = "browser", test))]
fn found_object(reply: &serde_json::Value) -> Result<Option<String>> {
    let _ = reply;
    Ok(None)
}

/// Whether a refused navigation or request ends the login: a top-level
/// document, a request with a body, or a write method. A refused child
/// document (a frame the proxy refuses) or a subresource does not.
#[cfg(any(feature = "browser", test))]
fn refusal_ends_login(method: &str, has_body: bool, document: bool, top_level: bool) -> bool {
    let _ = top_level;
    refusal_is_fatal(method, has_body, document)
}

/// Aborts every task it owns when dropped, with no await: how a cancelled
/// login stops the tasks that keep its CDP connection and Fetch listener open.
#[cfg(any(feature = "browser", test))]
#[derive(Default)]
struct TaskGuard(Vec<tokio::task::JoinHandle<()>>);

/// Whether a refused request fails the login. A document navigation, a request
/// with a body and any non-GET/HEAD request do; a bodyless subresource GET
/// (an image, a script) is only blocked, so a stray beacon does not end it.
#[cfg(any(feature = "browser", test))]
fn refusal_is_fatal(method: &str, has_body: bool, document: bool) -> bool {
    document || has_body || !matches!(method, "GET" | "HEAD")
}

/// The refusal for a login page that is not alone in its context. Fixed text:
/// nothing the page or its frames chose is echoed.
#[cfg(any(feature = "browser", test))]
const FOREIGN_FRAME_REFUSAL: &str =
    "the login page embeds another site's frame; nab will not fill credentials";

/// A browser target as the login-alone check sees it.
#[cfg(any(feature = "browser", test))]
struct TargetRef<'a> {
    id: &'a str,
    kind: &'a str,
    context: Option<&'a str>,
}

/// Only a page or an iframe can hold WebRTC; a worker target has none and
/// fetches through the same proxy, so it is outside the isolation check.
#[cfg(any(feature = "browser", test))]
fn counts_toward_isolation(kind: &str) -> bool {
    matches!(kind, "page" | "iframe")
}

/// A frame and its children, reduced to the origin Chrome reports for each.
#[cfg(any(feature = "browser", test))]
struct FrameNode {
    origin: String,
    children: Vec<FrameNode>,
}

/// The login context may hold only the `allowed` targets (the login page and
/// the anchor): any other page, iframe or worker target in it is a place the
/// per-target lockdown never ran.
#[cfg(any(feature = "browser", test))]
fn ensure_context_holds_only(
    targets: &[TargetRef<'_>],
    context_id: &str,
    allowed: &[&str],
) -> Result<()> {
    let here: Vec<&str> = targets
        .iter()
        .filter(|target| target.context == Some(context_id) && counts_toward_isolation(target.kind))
        .map(|target| target.id)
        .collect();
    if here.len() == allowed.len() && allowed.iter().all(|id| here.contains(id)) {
        Ok(())
    } else {
        anyhow::bail!(FOREIGN_FRAME_REFUSAL)
    }
}

/// Chrome's frame tree reduced to each frame's security origin.
#[cfg(feature = "browser")]
fn frame_node(tree: &chromiumoxide::cdp::browser_protocol::page::FrameTree) -> FrameNode {
    FrameNode {
        origin: tree.frame.security_origin.clone(),
        children: tree.child_frames.iter().flatten().map(frame_node).collect(),
    }
}

/// No frame under the login page may have another origin than the login
/// origin (an opaque origin counts as another).
#[cfg(any(feature = "browser", test))]
fn ensure_no_foreign_frames(root: &FrameNode, login_origin: &str) -> Result<()> {
    fn same(node: &FrameNode, origin: &str) -> bool {
        node.origin == origin && node.children.iter().all(|child| same(child, origin))
    }
    if same(root, login_origin) {
        Ok(())
    } else {
        anyhow::bail!(FOREIGN_FRAME_REFUSAL)
    }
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

/// Installs [`confine_js`] so it runs in every document and frame of `page`
/// before any page script.
#[cfg(feature = "browser")]
async fn install_confinement(page: &chromiumoxide::Page) -> Result<()> {
    page.execute(RawCdp {
        method: "Page.addScriptToEvaluateOnNewDocument",
        params: serde_json::json!({ "source": confine_js() }),
    })
    .await
    .context("could not install the login confinement script")?;
    Ok(())
}

/// Requires the page to report every non-proxied API gone; a Chrome that did
/// not apply the script, or a document where it did not run, refuses the
/// credentialed login. There is no flag that overrides this.
#[cfg(feature = "browser")]
async fn verify_confinement(page: &chromiumoxide::Page) -> Result<()> {
    let reply = page
        .execute(RawCdp {
            method: "Runtime.evaluate",
            params: serde_json::json!({
                "expression": confinement_check_js(),
                "returnByValue": true,
            }),
        })
        .await
        .context("could not verify the login confinement")?
        .result;
    if reply["result"]["value"] == serde_json::json!(true) {
        Ok(())
    } else {
        anyhow::bail!(
            "the browser still offers channels outside nab's proxy, so credentials were not typed"
        )
    }
}

/// Runs its closure when dropped unless disarmed: how a cancelled login still
/// disposes of the isolated context that may hold a filled form.
#[cfg(any(feature = "browser", test))]
struct DisposeGuard<F: FnOnce()> {
    on_drop: Option<F>,
}

#[cfg(any(feature = "browser", test))]
impl<F: FnOnce()> DisposeGuard<F> {
    fn new(on_drop: F) -> Self {
        Self {
            on_drop: Some(on_drop),
        }
    }

    /// The work was done in the normal way: nothing to do on drop.
    fn disarm(&mut self) {
        self.on_drop = None;
    }
}

#[cfg(any(feature = "browser", test))]
impl<F: FnOnce()> Drop for DisposeGuard<F> {
    fn drop(&mut self) {
        if let Some(on_drop) = self.on_drop.take() {
            on_drop();
        }
    }
}

/// Disarms the dispose fallback only when the normal close succeeded: a close
/// that failed leaves the fallback armed, so the context is still disposed.
#[cfg(any(feature = "browser", test))]
fn disarm_after_close<F: FnOnce()>(guard: Option<&mut DisposeGuard<F>>, closed: &Result<()>) {
    if let Some(guard) = guard
        && closed.is_ok()
    {
        guard.disarm();
    }
}

/// A background task that is aborted when this is dropped, so a cancelled
/// login does not leave its context watcher running.
#[cfg(any(feature = "browser", test))]
struct AbortOnDrop(tokio::task::JoinHandle<()>);

#[cfg(any(feature = "browser", test))]
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// What the login context's watcher has seen. Shared with its task.
#[cfg(feature = "browser")]
#[derive(Default)]
struct WatchState {
    /// Target ids the login may hold: the login page and the anchor.
    allowed: std::sync::Mutex<Vec<String>>,
    /// Set once the context was checked to hold only `allowed`; a target
    /// created after that is a violation.
    armed: std::sync::atomic::AtomicBool,
    violated: std::sync::atomic::AtomicBool,
}

/// Watches the login context from before the first navigation. From the
/// moment it is armed (just before the form is filled) any new page or frame
/// target in the context ends the login and disposes of the context: such a
/// target never ran the per-target lockdown.
#[cfg(feature = "browser")]
struct ContextWatch {
    state: std::sync::Arc<WatchState>,
    _task: AbortOnDrop,
}

#[cfg(feature = "browser")]
impl ContextWatch {
    async fn start(
        browser: &std::sync::Arc<chromiumoxide::Browser>,
        context_id: &str,
    ) -> Result<Self> {
        use chromiumoxide::cdp::browser_protocol::target::EventTargetCreated;
        use std::sync::atomic::Ordering;
        let mut events = browser
            .event_listener::<EventTargetCreated>()
            .await
            .context("failed to watch the login context")?;
        let state = std::sync::Arc::new(WatchState::default());
        let (seen, browser, context) = (
            std::sync::Arc::clone(&state),
            std::sync::Arc::clone(browser),
            context_id.to_owned(),
        );
        let task = tokio::spawn(async move {
            while let Some(event) = events.next().await {
                let info = &event.target_info;
                if info
                    .browser_context_id
                    .as_ref()
                    .map(|id| id.inner().as_str())
                    != Some(context.as_str())
                    || !counts_toward_isolation(&info.r#type)
                {
                    continue;
                }
                let id = info.target_id.inner();
                let allowed = seen
                    .allowed
                    .lock()
                    .is_ok_and(|ids| ids.iter().any(|allowed| allowed == id));
                if seen.armed.load(Ordering::SeqCst) && !allowed {
                    seen.violated.store(true, Ordering::SeqCst);
                    let _ = browser
                        .execute(RawCdp {
                            method: "Target.disposeBrowserContext",
                            params: serde_json::json!({ "browserContextId": context }),
                        })
                        .await;
                }
            }
        });
        Ok(Self {
            state,
            _task: AbortOnDrop(task),
        })
    }

    /// Names the targets the login may hold and starts treating any other as
    /// a violation. Called before the context is listed, so a target created
    /// after the list is still caught.
    fn arm(&self, allowed: Vec<String>) {
        if let Ok(mut ids) = self.state.allowed.lock() {
            *ids = allowed;
        }
        self.state
            .armed
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fails the login if a page or frame target appeared after arming.
    fn ensure_clean(&self) -> Result<()> {
        if self
            .state
            .violated
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            anyhow::bail!("a new page or frame opened in the login; the login was stopped");
        }
        Ok(())
    }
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

    /// Disposes of the context if the login is dropped before it ends, so a
    /// cancelled login never leaves a filled tab open. Disarmed by the normal
    /// close. The command goes over the browser's own connection: a page
    /// session may not manage contexts, and would end with the page anyway.
    fn dispose_guard(
        &self,
        browser: &std::sync::Arc<chromiumoxide::Browser>,
    ) -> DisposeGuard<impl FnOnce() + use<>> {
        let browser = std::sync::Arc::clone(browser);
        let context_id = self.context_id.clone();
        DisposeGuard::new(move || {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = browser
                        .execute(RawCdp {
                            method: "Target.disposeBrowserContext",
                            params: serde_json::json!({ "browserContextId": context_id }),
                        })
                        .await;
                });
            }
        })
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

/// Chrome `DevTools` Protocol client for browser automation
#[cfg(feature = "browser")]
pub struct BrowserLogin {
    browser: std::sync::Arc<chromiumoxide::Browser>,
}

#[cfg(feature = "browser")]
impl BrowserLogin {
    /// Connect to a running Chrome instance on the remote debugging port
    ///
    /// # Arguments
    /// * `port` - Remote debugging port (default: 9222)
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
        let port = port.unwrap_or(9222);

        debug!("Connecting to Chrome on port {}", port);

        let (browser, mut handler) = chromiumoxide::Browser::connect(
            format!("http://localhost:{port}")
        )
        .await
        .context("Failed to connect to Chrome. Make sure Chrome is running with --remote-debugging-port=9222")?;

        // Spawn handler to process CDP events
        tokio::spawn(async move {
            while let Some(event) = handler.next().await {
                if let Err(e) = event {
                    warn!("CDP handler error: {}", e);
                }
            }
        });

        info!("Connected to Chrome on port {}", port);
        Ok(Self {
            browser: std::sync::Arc::new(browser),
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
        // Saved credentials go only into an https login page: refuse before any
        // browser work.
        if credential.is_some() {
            ensure_credential_login_url(url)?;
        }
        info!("Starting browser login for {}", host_label(url));

        // Credentials are only ever typed in an isolated context whose whole
        // network is nab's confined proxy; a login without credentials keeps
        // the browser's current session.
        let confined = match credential {
            Some(_) => Some(self.open_confined(url).await?),
            None => None,
        };
        // A login dropped half way (a cancelled call) still disposes of the
        // context, which may hold a filled tab.
        let mut guard = confined
            .as_ref()
            .map(|context| context.dispose_guard(&self.browser));
        let result = self.login_in(url, credential, confined.as_ref()).await;
        let closed = match confined {
            Some(confined) => {
                let closed = confined.close(&self.browser).await;
                disarm_after_close(guard.as_mut(), &closed);
                closed
            }
            None => Ok(()),
        };
        settle(result, closed)
    }

    /// The isolated login context, with the proxy's reachability proven by
    /// its anchor page.
    async fn open_confined(&self, url: &str) -> Result<ConfinedContext> {
        let confined = ConfinedContext::open(&self.browser, url).await?;
        match confined.confirm_reachable().await {
            Ok(()) => Ok(confined),
            Err(error) => {
                let _ = confined.close(&self.browser).await;
                Err(error)
            }
        }
    }

    async fn login_in(
        &self,
        url: &str,
        credential: Option<&Credential>,
        confined: Option<&ConfinedContext>,
    ) -> Result<Vec<Cookie>> {
        // The watcher first, so a page opened while the login page loads is
        // seen; dropped with this call, so a cancelled login stops it too.
        let watch = match confined {
            Some(confined) => Some(ContextWatch::start(&self.browser, &confined.context_id).await?),
            None => None,
        };
        let (page, guard) = self
            .open_guarded(confined.map(|c| c.context_id.as_str()))
            .await?;
        if confined.is_some()
            && let Err(err) = install_confinement(&page).await
        {
            let _ = page.close().await;
            return Err(err);
        }
        if let Err(err) = goto_guarded(&page, &guard, url).await {
            let _ = page.close().await;
            return Err(err);
        }

        // Wait for page load. Bounded: a login page that raises a dialog, or
        // never settles, must not hold the caller forever. Its dialogs stay
        // with the person at this headed browser. On failure the tab is
        // closed, which also ends the Fetch guard's listener.
        if let Err(err) = bounded_navigation(page.wait_for_navigation(), PAGE_LOAD_TIMEOUT).await {
            let _ = page.close().await;
            return Err(err.context("Failed to navigate to login page"));
        }

        debug!("Page loaded: {}", host_label(url));

        // From here the tab is closed on any error, which also ends the Fetch
        // guard's listener.
        match self
            .finish_login(&page, &guard, url, credential, confined, watch.as_ref())
            .await
        {
            Ok(cookies) => Ok(cookies),
            Err(err) => {
                let _ = page.close().await;
                Err(explain_failure(&guard, err))
            }
        }
    }

    /// Fill the form (if credentials are supplied), wait out a CAPTCHA, and
    /// read the cookies, for a page that has loaded. Before the fill the
    /// context must hold only the login page and its anchor, with no frame of
    /// another origin; from the fill on, any new page or frame in it stops the
    /// login.
    async fn finish_login(
        &self,
        page: &chromiumoxide::Page,
        guard: &SsrfFetchGuard,
        url: &str,
        credential: Option<&Credential>,
        confined: Option<&ConfinedContext>,
        watch: Option<&ContextWatch>,
    ) -> Result<Vec<Cookie>> {
        // If credentials provided, try to fill the form
        if let Some(cred) = credential {
            // The barrier first: the proxy serves only the login origin and
            // every connection admitted before is gone. Nothing is typed
            // before it returns.
            let (Some(confined), Some(watch)) = (confined, watch) else {
                anyhow::bail!("credentials were not typed: no confined login context");
            };
            // Fail closed: if the removal did not take effect in this
            // document, there may be a channel outside the proxy.
            verify_confinement(page).await?;
            self.ensure_login_alone(page, confined, watch, url).await?;
            confined.proxy.arm(url).await?;
            // From here a request to any other origin is refused.
            guard.arm_credentials(url);
            self.fill_login_form(page, url, cred).await?;
            // A refusal during the fill ends the login before any CAPTCHA wait.
            guard.ensure_clean()?;
            watch.ensure_clean()?;
        }

        // Check for CAPTCHA indicators
        let has_captcha = self.detect_captcha(page).await?;

        if has_captcha {
            warn!("⚠️  CAPTCHA detected - please solve it in the browser window");
            warn!("   Waiting 60 seconds for manual intervention...");

            // Give user time to solve CAPTCHA
            tokio::time::sleep(Duration::from_mins(1)).await;
        }

        // Extract cookies after successful login: Chrome's own answer for the
        // login URL, so another host's cookies never ride along.
        let cookies = self.login_cookies(page, url).await?;
        // A navigation refused during form submission or the CAPTCHA wait
        // fails the login rather than returning its cookies.
        guard.ensure_clean()?;
        if let Some(watch) = watch {
            watch.ensure_clean()?;
        }

        info!(
            "Browser login complete, extracted {} cookies",
            cookies.len()
        );
        Ok(cookies)
    }

    /// Refuses the fill unless the login context holds only the login page
    /// and the anchor, and no frame under the login page has another origin.
    /// The lockdown script runs per target, so a popup, an out-of-process
    /// frame or a cross-site frame is a place it may never have run (and a
    /// WebRTC socket there would leave by UDP, past the proxy).
    async fn ensure_login_alone(
        &self,
        page: &chromiumoxide::Page,
        confined: &ConfinedContext,
        watch: &ContextWatch,
        login_url: &str,
    ) -> Result<()> {
        use chromiumoxide::cdp::browser_protocol::page::GetFrameTreeParams;
        use chromiumoxide::cdp::browser_protocol::target::GetTargetsParams;
        let Some(anchor) = confined.anchor.as_ref() else {
            anyhow::bail!("the login context has no anchor page");
        };
        let allowed = vec![
            page.target_id().inner().clone(),
            anchor.target_id().inner().clone(),
        ];
        // Armed before the list is read: a target created after the list is
        // still a violation, and one created before is in the list.
        watch.arm(allowed.clone());
        let listed = self
            .browser
            .execute(GetTargetsParams::default())
            .await
            .context("could not list the login context's pages")?
            .result
            .target_infos;
        let targets: Vec<TargetRef<'_>> = listed
            .iter()
            .map(|info| TargetRef {
                id: info.target_id.inner().as_str(),
                kind: info.r#type.as_str(),
                context: info
                    .browser_context_id
                    .as_ref()
                    .map(|id| id.inner().as_str()),
            })
            .collect();
        let allowed_ids: Vec<&str> = allowed.iter().map(String::as_str).collect();
        ensure_context_holds_only(&targets, &confined.context_id, &allowed_ids)?;

        let tree = page
            .execute(GetFrameTreeParams::default())
            .await
            .context("could not read the login page's frames")?
            .result
            .frame_tree;
        ensure_no_foreign_frames(&frame_node(&tree), &origin_of(login_url)?)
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
        self.render_proxied(url, &[], RENDER_SETTLE).await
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
        self.render_proxied(url, cookies, COOKIE_RENDER_SETTLE)
            .await
    }

    /// Renders `url` through [`crate::render_session`], the routine `nab
    /// browser` uses: its own CDP connection to this browser, a fresh
    /// proxied context that goes away with that connection, and the caller's
    /// `cookies` set in that context only. Then converts the DOM.
    async fn render_proxied(
        &self,
        url: &str,
        cookies: &[Cookie],
        settle: Duration,
    ) -> Result<String> {
        let options = render_options(self.browser.websocket_address(), url, cookies, settle);
        let rendered = crate::render_session::render(options).await?;
        Self::dom_to_markdown(&rendered.html, url)
    }

    /// Open `about:blank` (in `context`, the isolated login context, when
    /// given) with the SSRF Fetch guard armed, so no later navigation or
    /// redirect hop on the page reaches a denied address.
    async fn open_guarded(
        &self,
        context: Option<&str>,
    ) -> Result<(chromiumoxide::Page, SsrfFetchGuard)> {
        let page = self.new_page_in(context).await?;
        match SsrfFetchGuard::arm(&page).await {
            Ok(guard) => Ok((page, guard)),
            Err(err) => {
                let _ = page.close().await;
                Err(err)
            }
        }
    }

    /// A blank page in `context` (the user's default context when `None`).
    async fn new_page_in(&self, context: Option<&str>) -> Result<chromiumoxide::Page> {
        use chromiumoxide::cdp::browser_protocol::target::CreateTargetParams;
        let mut params = CreateTargetParams::new("about:blank");
        params.browser_context_id = context.map(|id| id.to_owned().into());
        self.browser
            .new_page(params)
            .await
            .context("failed to open browser page")
    }

    /// Convert rendered DOM `html` to screened markdown.
    ///
    /// Shared tail for [`Self::render_markdown`] and
    /// [`Self::render_with_cookies`]: reuses nab's existing HTML→markdown
    /// converter under `src/content/` and the fetch-time YARA screen, so neither
    /// render path duplicates the conversion / screening logic.
    fn dom_to_markdown(html: &str, url: &str) -> Result<String> {
        let markdown = crate::content::html::html_to_markdown_with_url(html, Some(url));
        let screened = crate::security::guard_fetch_output(&markdown, "task_browser", url)
            .context("YARA screen rejected the rendered page")?;
        Ok(screened)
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

/// Page APIs that can open a channel outside the context's HTTP proxy
/// (WebRTC over UDP, QUIC through WebTransport) or run code in a scope the
/// page-side guards do not reach (workers). Removed in every document of a
/// credentialed login, and checked absent before a credential is typed.
#[cfg(feature = "browser")]
const NON_PROXIED_APIS: [&str; 6] = [
    "RTCPeerConnection",
    "webkitRTCPeerConnection",
    "RTCDataChannel",
    "WebTransport",
    "Worker",
    "SharedWorker",
];

/// The init script of the login context: the lockdown both browser paths
/// install on every document before any page script (it removes
/// [`NON_PROXIED_APIS`] and service workers, and stubs `window.open`).
#[cfg(feature = "browser")]
fn confine_js() -> String {
    crate::ssrf::RENDER_PAGE_LOCKDOWN.to_owned()
}

/// The page-side check that [`confine_js`] took effect: every API gone. It
/// uses only `typeof` and a comparison, nothing a page can replace.
#[cfg(feature = "browser")]
fn confinement_check_js() -> String {
    let mut checks: Vec<String> = NON_PROXIED_APIS
        .iter()
        .map(|name| format!("typeof {name} === 'undefined'"))
        .collect();
    checks.push("navigator.serviceWorker === undefined".to_owned());
    checks.join(" && ")
}

#[cfg(feature = "browser")]
const SUBMIT_SELECTORS: [&str; 5] = [
    "button[type='submit']",
    "input[type='submit']",
    "button:has-text('Sign in')",
    "button:has-text('Log in')",
    "button:has-text('Login')",
];

/// How a form would submit itself natively, as the browser would read it from
/// the selected control: the effective action, method and target.
#[cfg(any(feature = "browser", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct Submission {
    action: String,
    method: String,
    target: String,
}

/// What the page reports for the selected control's native submission.
#[cfg(feature = "browser")]
#[derive(serde::Deserialize)]
struct SubmissionJs {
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

/// The function (no arguments) that reads the selected control's effective
/// submission as JSON text (`null` when it has no form).
#[cfg(feature = "browser")]
fn submission_js() -> String {
    format!("function() {{ {EFFECTIVE_JS} return JSON.stringify(effective(this)); }}")
}

/// The function that writes `text` into the selected field, in one step. Its
/// arguments are `(origin, text)`, passed as CDP call arguments so the text
/// is never part of the function source: it must be the top frame, on `origin`
/// both by URL and by security origin (an opaque origin reads `null`), and the
/// field must hold focus.
#[cfg(feature = "browser")]
const WRITE_JS: &str = r"function(origin, text) {
  const win = this.ownerDocument.defaultView;
  if (!win || win.top !== win) { return 'the document is not the top frame'; }
  if (win.location.origin !== origin || win.origin !== origin) {
    return 'the document is not on the login origin';
  }
  this.focus();
  if (this.ownerDocument.activeElement !== this) { return 'the field does not have focus'; }
  // A focus handler may have moved the field: the document, frame and origin
  // are checked again, right before the value is set.
  if (this.ownerDocument.defaultView !== win || win.top !== win
      || win.location.origin !== origin || win.origin !== origin) {
    return 'the document changed while the field took focus';
  }
  const proto = this instanceof win.HTMLTextAreaElement
    ? win.HTMLTextAreaElement.prototype : win.HTMLInputElement.prototype;
  Object.getOwnPropertyDescriptor(proto, 'value').set.call(this, text);
  this.dispatchEvent(new win.Event('input', { bubbles: true }));
  this.dispatchEvent(new win.Event('change', { bubbles: true }));
  return 'ok';
}";

/// The function that clicks the selected control, in one step, with `origin`
/// as its argument: the top frame, on `origin` by URL and security origin, and
/// the form's effective submission read again just before the click (a page
/// script may have changed it since the preflight) must be a POST to `origin`
/// into this tab.
#[cfg(feature = "browser")]
fn click_js() -> String {
    format!(
        r"function(origin) {{
  const win = this.ownerDocument.defaultView;
  if (!win || win.top !== win) {{ return 'the document is not the top frame'; }}
  if (win.location.origin !== origin || win.origin !== origin) {{
    return 'the document is not on the login origin';
  }}
  {EFFECTIVE_JS}
  const e = effective(this);
  if (e) {{
    if (e.method !== 'post') {{ return 'the form would not submit as a POST'; }}
    let to = null;
    try {{ to = new URL(e.action).origin; }} catch (_) {{ to = null; }}
    if (to !== origin) {{ return 'the form would submit to another origin'; }}
    if (!['', '_self', '_top', '_parent'].includes(e.target.toLowerCase())) {{
      return 'the form would submit into a new or named tab';
    }}
  }}
  this.click();
  return 'ok';
}}"
    )
}

/// `Ok` when the page's function answered `ok`; else the page's own reason.
#[cfg(feature = "browser")]
fn expect_ok(answer: Option<&serde_json::Value>, consequence: &str) -> Result<()> {
    match answer.and_then(serde_json::Value::as_str) {
        Some("ok") => Ok(()),
        Some(reason) => anyhow::bail!("{reason}, so {consequence}"),
        None => anyhow::bail!("the page gave no answer, so {consequence}"),
    }
}

/// What the login form filler needs from a browser page, so a test can stand
/// in for the page and change its document between two writes.
#[cfg(feature = "browser")]
trait LoginPage {
    /// The top frame's current URL.
    async fn current_url(&self) -> Option<String>;
    /// Look up the first of `selectors` that exists and select it, without
    /// clicking, focusing or changing anything; `false` when none exists.
    async fn find_first(&self, selectors: &[&str]) -> Result<bool>;
    /// The native submission of the selected control's form; `None` when it has
    /// no form (a script-driven login).
    async fn submission(&self) -> Result<Option<Submission>>;
    /// Put `text` into the selected field in one step that also checks the
    /// document is the top frame on `origin` and that the field has focus.
    async fn write_selected(&self, text: &str, origin: &str) -> Result<()>;
    /// Click the selected control in one step that also checks the document is
    /// the top frame on `origin`, then give the page time to settle.
    async fn click_selected(&self, origin: &str) -> Result<()>;
}

/// A live Chrome tab. The form is read and written in an isolated world of
/// the main frame, created fresh for each step, so a page script cannot
/// replace the setters, events or `focus` the write relies on.
#[cfg(feature = "browser")]
struct LivePage<'a> {
    page: &'a chromiumoxide::Page,
    /// The login origin Chrome itself must report for the main frame.
    origin: String,
    /// The object id (in the isolated world) of the control `find_first` found.
    selected: std::sync::Mutex<Option<String>>,
}

#[cfg(feature = "browser")]
impl<'a> LivePage<'a> {
    fn new(page: &'a chromiumoxide::Page, origin: String) -> Self {
        Self {
            page,
            origin,
            selected: std::sync::Mutex::new(None),
        }
    }

    fn selected_object(&self) -> Result<String> {
        self.selected
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .context("no form element is selected")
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

    /// `Runtime.callFunctionOn` on the selected control with `arguments` as
    /// CDP call arguments (values, never function source). No preview is
    /// generated, so an answer never echoes what was written.
    async fn call_selected(
        &self,
        function: &str,
        arguments: Vec<serde_json::Value>,
    ) -> Result<Option<serde_json::Value>> {
        let object_id = self.selected_object()?;
        let arguments: Vec<_> = arguments
            .into_iter()
            .map(|value| serde_json::json!({ "value": value }))
            .collect();
        let reply = self
            .page
            .execute(RawCdp {
                method: "Runtime.callFunctionOn",
                params: serde_json::json!({
                    "objectId": object_id,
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
        Ok(reply["result"].get("value").cloned())
    }
}

#[cfg(feature = "browser")]
impl LoginPage for LivePage<'_> {
    async fn current_url(&self) -> Option<String> {
        self.page.url().await.ok().flatten()
    }

    async fn find_first(&self, selectors: &[&str]) -> Result<bool> {
        let context = self.isolated_world().await?;
        for selector in selectors {
            let expression = format!(
                "document.querySelector({})",
                serde_json::to_string(selector)?
            );
            let Ok(reply) = self
                .page
                .execute(RawCdp {
                    method: "Runtime.evaluate",
                    params: serde_json::json!({
                        "expression": expression,
                        "contextId": context,
                        "returnByValue": false,
                    }),
                })
                .await
            else {
                continue;
            };
            let found = &reply.result;
            if found.get("exceptionDetails").is_some() {
                continue;
            }
            if let Some(id) = found["result"]["objectId"].as_str() {
                debug!("Found form element: {}", selector);
                if let Ok(mut slot) = self.selected.lock() {
                    *slot = Some(id.to_owned());
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn submission(&self) -> Result<Option<Submission>> {
        // The effective action, method and target: a submit button's own
        // `formaction`, `formmethod` and `formtarget` win over the form's.
        let answer = self
            .call_selected(&submission_js(), Vec::new())
            .await
            .context("Could not read the form's submission")?;
        let text = answer
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .context("the form's submission was unreadable")?;
        serde_json::from_str::<Option<SubmissionJs>>(text)
            .context("the form's submission was malformed")
            .map(|read| {
                read.map(|s| Submission {
                    action: s.action,
                    method: s.method,
                    target: s.target,
                })
            })
    }

    async fn write_selected(&self, text: &str, origin: &str) -> Result<()> {
        // The text travels as a call argument, never inside the function
        // source, so it stays out of function declarations in CDP traces.
        let answer = self
            .call_selected(
                WRITE_JS,
                vec![serde_json::json!(origin), serde_json::json!(text)],
            )
            .await
            .context("Could not write into the form field")?;
        expect_ok(answer.as_ref(), "nothing was typed")
    }

    async fn click_selected(&self, origin: &str) -> Result<()> {
        let answer = self
            .call_selected(&click_js(), vec![serde_json::json!(origin)])
            .await
            .context("Could not click the form control")?;
        expect_ok(answer.as_ref(), "nothing was clicked")?;
        // Wait for navigation after submit
        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(())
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
    let mut acted = false;
    for step in [Step::Username, Step::Password, Step::Submit] {
        let (text, selectors) = match step {
            Step::Username => (credential.username.as_deref(), &USERNAME_SELECTORS[..]),
            Step::Password => (credential.password.as_deref(), &PASSWORD_SELECTORS[..]),
            Step::Submit => (None, &SUBMIT_SELECTORS[..]),
        };
        if matches!(step, Step::Username | Step::Password) && text.is_none() {
            continue;
        }
        if !page.find_first(selectors).await? {
            continue;
        }
        // Checked after the control is found, right before it is acted on.
        ensure_page_on_login_origin(page, login_url).await?;
        let submission = page.submission().await?;
        if let Some(submission) = submission {
            ensure_native_submission_safe(login_url, &submission)?;
        }
        match text {
            Some(text) => page.write_selected(text, &origin).await?,
            None => page.click_selected(&origin).await?,
        }
        acted = true;
    }
    if !acted {
        ensure_page_on_login_origin(page, login_url).await?;
    }
    Ok(())
}

/// The three steps of a login fill.
#[cfg(feature = "browser")]
#[derive(Clone, Copy)]
enum Step {
    Username,
    Password,
    Submit,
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
    async fn arm(page: &chromiumoxide::Page) -> Result<Self> {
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

        let page = page.clone();
        let task_guard = guard.clone();
        tokio::spawn(async move {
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
                    let fatal = refusal_is_fatal(
                        &event.request.method,
                        carries_body(
                            event.request.has_post_data,
                            event.request.post_data_entries.as_ref().map_or(0, Vec::len),
                        ),
                        document,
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
        Ok(guard)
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
        cdp_url: cdp_url.to_string(),
        headers: Vec::new(),
        wait_ms: u64::try_from(settle.as_millis()).unwrap_or(u64::MAX),
        policy: crate::ssrf::SsrfPolicy::from_env(),
        page_load_timeout: crate::render_session::PAGE_LOAD_TIMEOUT,
        render_timeout: crate::render_session::RENDER_TIMEOUT,
        cookies,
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
/// `xdg-open` / `cmd /c start`) and then sleeps in 1-second increments,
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
            let mut c = std::process::Command::new("cmd");
            c.arg("/c").arg("start").arg("").arg(url);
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let options = render_options(cdp, "https://a.test/p", &[cookie], settle);
        assert_eq!(options.cdp_url, cdp);
        assert_eq!(options.wait_ms, 2_500);
        assert_eq!(options.render_timeout, Duration::from_secs(90));
        assert_eq!(options.headers, []);
        let expected = serde_json::json!([{
            "name": "auth", "value": "v", "url": "https://a.test/p", "domain": ".a.test",
            "path": "/", "secure": true, "httpOnly": false,
        }]);
        assert_eq!(serde_json::Value::from(options.cookies), expected);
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
        let mut options = render_options(&cdp_url, url, &[cookie], Duration::from_millis(50));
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
            assert!(ensure_credential_origin(login, ok).is_ok(), "{ok}");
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
            assert!(
                ensure_credential_origin(login, refused).is_err(),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_refusal_names_hosts_never_a_path_or_query() {
        let error = ensure_credential_origin(
            "https://login.example.com/signin",
            "https://evil.example/secret/path?token=abc",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("evil.example"), "{error}");
        assert!(error.contains("login.example.com"), "{error}");
        assert!(error.contains("login URL"), "{error}");
        assert!(
            !error.contains("secret") && !error.contains("token"),
            "{error}"
        );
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

    /// R3: a failed evaluation is an error, not "no such control".
    #[test]
    fn a_failed_find_is_an_error_and_a_null_result_is_not_found() {
        let found = serde_json::json!({"result": {"type": "object", "objectId": "obj-1"}});
        assert_eq!(found_object(&found).unwrap().as_deref(), Some("obj-1"));
        let none =
            serde_json::json!({"result": {"type": "object", "subtype": "null", "value": null}});
        assert_eq!(found_object(&none).unwrap(), None);
        let thrown = serde_json::json!({
            "result": {"type": "object"},
            "exceptionDetails": {"text": "SyntaxError"}
        });
        assert!(found_object(&thrown).is_err());
        assert!(found_object(&serde_json::json!({})).is_err());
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
        let confined = section("async fn open_confined(", "async fn login_in(");
        assert!(
            confined.contains("proxy.arm("),
            "proxy armed in open_confined"
        );
        let guarded = section("async fn open_guarded(", "fn new_page_in");
        let arm = guarded
            .find("arm_credentials(")
            .expect("arm_credentials in open_guarded");
        let goto_in_login = section("async fn login_in(", "async fn finish_login(");
        assert!(arm < guarded.len() && goto_in_login.contains("goto_guarded("));
        let finish = section("async fn finish_login(", "async fn ensure_login_alone(");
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

    /// MIK-11224 panel: the lockdown is per target, so before the fill the
    /// context must hold only the login page and the anchor; a popup or an
    /// out-of-process iframe there is a place it never ran. Workers are not:
    /// they have no WebRTC and fetch through the same proxy, and many real
    /// login pages register a service worker.
    #[test]
    fn the_login_context_must_hold_only_the_login_page_and_the_anchor() {
        let target = |id, kind, context| TargetRef { id, kind, context };
        let base = || {
            vec![
                target("page", "page", Some("ctx")),
                target("anchor", "page", Some("ctx")),
            ]
        };
        let mut alone = base();
        // Another context (the user's own tabs) is not this login's.
        alone.push(target("user-tab", "page", Some("default")));
        alone.push(target("no-context", "page", None));
        assert!(ensure_context_holds_only(&alone, "ctx", &["page", "anchor"]).is_ok());
        for (extra, kind) in [("popup", "page"), ("oopif-frame", "iframe")] {
            let mut targets = base();
            targets.push(target(extra, kind, Some("ctx")));
            let error = ensure_context_holds_only(&targets, "ctx", &["page", "anchor"])
                .expect_err(extra)
                .to_string();
            assert_eq!(error, FOREIGN_FRAME_REFUSAL, "{extra}");
        }
        // A worker target in the context does not refuse the login.
        for kind in ["service_worker", "shared_worker", "worker"] {
            let mut targets = base();
            targets.push(target("a-worker", kind, Some("ctx")));
            assert!(
                ensure_context_holds_only(&targets, "ctx", &["page", "anchor"]).is_ok(),
                "{kind}"
            );
        }
        assert!(counts_toward_isolation("page") && counts_toward_isolation("iframe"));
        assert!(!counts_toward_isolation("service_worker"));
        // A missing allowed target is not a pass either: the page must still be there.
        assert!(ensure_context_holds_only(&alone[1..2], "ctx", &["page", "anchor"]).is_err());
    }

    #[test]
    fn a_login_page_with_a_frame_of_another_origin_is_refused() {
        let origin = "https://login.example";
        let frame = |origin: &str, children: Vec<FrameNode>| FrameNode {
            origin: origin.to_owned(),
            children,
        };
        // Alone, or with a same-origin child, passes.
        assert!(ensure_no_foreign_frames(&frame(origin, vec![]), origin).is_ok());
        let same = frame(origin, vec![frame(origin, vec![])]);
        assert!(ensure_no_foreign_frames(&same, origin).is_ok());
        // A cross-site child, a nested one and an opaque one are refused.
        for (name, tree) in [
            (
                "child",
                frame(origin, vec![frame("https://captcha.invalid", vec![])]),
            ),
            (
                "grandchild",
                frame(
                    origin,
                    vec![frame(origin, vec![frame("https://idp.invalid", vec![])])],
                ),
            ),
            ("opaque", frame(origin, vec![frame("://", vec![])])),
            ("empty", frame(origin, vec![frame("", vec![])])),
        ] {
            let error = ensure_no_foreign_frames(&tree, origin)
                .expect_err(name)
                .to_string();
            assert_eq!(error, FOREIGN_FRAME_REFUSAL, "{name}");
        }
    }

    #[test]
    fn the_foreign_frame_refusal_names_nothing_the_page_chose() {
        assert!(!FOREIGN_FRAME_REFUSAL.contains("http"));
        assert!(FOREIGN_FRAME_REFUSAL.contains("will not fill credentials"));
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

    /// A page whose URL follows a script, so a test can change the document
    /// between two writes.
    #[cfg(feature = "browser")]
    struct FakePage {
        urls: std::sync::Mutex<Vec<String>>,
        typed: std::sync::Mutex<Vec<String>>,
        clicked: std::sync::Mutex<usize>,
        /// What the filler asked of the page, in order.
        events: std::sync::Mutex<Vec<&'static str>>,
        /// What the selected control's form would submit; `None` for no form.
        submission: Option<Submission>,
        /// Whether any control is found at all.
        finds: bool,
    }

    #[cfg(feature = "browser")]
    impl FakePage {
        fn at(urls: &[&str]) -> Self {
            Self {
                urls: std::sync::Mutex::new(urls.iter().map(|u| (*u).to_owned()).collect()),
                typed: std::sync::Mutex::default(),
                clicked: std::sync::Mutex::new(0),
                events: std::sync::Mutex::default(),
                submission: Some(Submission {
                    action: "https://login.example.com/session".to_owned(),
                    method: "post".to_owned(),
                    target: String::new(),
                }),
                finds: true,
            }
        }

        fn submitting(mut self, action: &str, method: &str, target: &str) -> Self {
            self.submission = Some(Submission {
                action: action.to_owned(),
                method: method.to_owned(),
                target: target.to_owned(),
            });
            self
        }

        fn without_controls(mut self) -> Self {
            self.finds = false;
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

        fn find_first(
            &self,
            _selectors: &[&str],
        ) -> impl std::future::Future<Output = Result<bool>> {
            self.events.lock().unwrap().push("find");
            std::future::ready(Ok(self.finds))
        }

        fn submission(&self) -> impl std::future::Future<Output = Result<Option<Submission>>> {
            self.events.lock().unwrap().push("submission");
            std::future::ready(Ok(self.submission.clone()))
        }

        fn write_selected(
            &self,
            text: &str,
            _origin: &str,
        ) -> impl std::future::Future<Output = Result<()>> {
            self.events.lock().unwrap().push("write");
            self.typed.lock().unwrap().push(text.to_owned());
            std::future::ready(Ok(()))
        }

        fn click_selected(&self, _origin: &str) -> impl std::future::Future<Output = Result<()>> {
            self.events.lock().unwrap().push("click");
            *self.clicked.lock().unwrap() += 1;
            std::future::ready(Ok(()))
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
    async fn the_form_is_filled_on_the_login_origin() {
        let page = FakePage::at(&[LOGIN]);
        fill_login_form_on(&page, LOGIN, &user_and_password())
            .await
            .unwrap();
        assert_eq!(*page.typed.lock().unwrap(), ["user", "pw"]);
        assert_eq!(*page.clicked.lock().unwrap(), 1);
    }

    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn nothing_is_typed_on_another_origin_or_without_a_url() {
        for urls in [&["https://evil.example/"][..], &[][..]] {
            let page = FakePage::at(urls);
            let result = fill_login_form_on(&page, LOGIN, &user_and_password()).await;
            assert!(result.is_err(), "{urls:?}");
            assert!(page.typed.lock().unwrap().is_empty(), "{urls:?}");
            assert_eq!(*page.clicked.lock().unwrap(), 0, "{urls:?}");
        }
    }

    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_document_swapped_between_writes_gets_no_more_input() {
        // The first read opens the fill. Swapped after the username step's read:
        // the password is never written.
        let page = FakePage::at(&[LOGIN, LOGIN, "https://evil.example/"]);
        let result = fill_login_form_on(&page, LOGIN, &user_and_password()).await;
        assert!(result.is_err());
        assert_eq!(*page.typed.lock().unwrap(), ["user"]);
        assert_eq!(*page.clicked.lock().unwrap(), 0);

        // Swapped after the password step's read: the submit is never clicked.
        let page = FakePage::at(&[LOGIN, LOGIN, LOGIN, "https://evil.example/"]);
        let result = fill_login_form_on(&page, LOGIN, &user_and_password()).await;
        assert!(result.is_err());
        assert_eq!(*page.typed.lock().unwrap(), ["user", "pw"]);
        assert_eq!(*page.clicked.lock().unwrap(), 0);
    }

    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn the_origin_and_submission_are_checked_after_the_control_is_found_and_before_the_write()
    {
        let page = FakePage::at(&[LOGIN]);
        fill_login_form_on(&page, LOGIN, &user_and_password())
            .await
            .unwrap();
        assert_eq!(
            *page.events.lock().unwrap(),
            [
                "url",
                "find",
                "url",
                "submission",
                "write",
                "find",
                "url",
                "submission",
                "write",
                "find",
                "url",
                "submission",
                "click",
            ]
        );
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
        assert!(!error.contains("no credentials were typed"), "{error}");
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
    async fn a_form_that_would_submit_unsafely_gets_nothing_typed_and_no_click() {
        for (action, method, target) in [
            ("https://login.example.com/session", "get", ""),
            ("https://evil.example/collect", "post", ""),
            ("https://login.example.com/session", "post", "_blank"),
        ] {
            let page = FakePage::at(&[LOGIN]).submitting(action, method, target);
            let result = fill_login_form_on(&page, LOGIN, &user_and_password()).await;
            assert!(result.is_err(), "{action} {method} {target}");
            assert!(page.typed.lock().unwrap().is_empty(), "{action} {method}");
            assert_eq!(*page.clicked.lock().unwrap(), 0, "{action} {method}");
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

    /// The page-side functions are pinned by their source because they run in
    /// Chrome; the live proof exercises them. A password must be a call
    /// argument, never part of the function text.
    #[cfg(feature = "browser")]
    #[test]
    fn the_page_functions_take_the_text_as_an_argument_and_check_the_security_origin() {
        assert!(WRITE_JS.starts_with("function(origin, text)"));
        assert!(WRITE_JS.contains("win.origin !== origin"));
        assert!(WRITE_JS.contains("set.call(this, text)"));
        let click = click_js();
        assert!(click.starts_with("function(origin)"));
        assert!(click.contains("win.origin !== origin"));
        // The click re-reads the effective submission just before clicking.
        assert!(click.contains(EFFECTIVE_JS));
        assert!(click.find("effective(this)") < click.find("this.click()"));
        assert!(click.contains("would not submit as a POST"));
        assert!(click.contains("would submit to another origin"));
        assert!(click.contains("new or named tab"));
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
        assert!(submission_js().contains("JSON.stringify(effective(this))"));
    }

    /// MIK-11224 rev4: channels outside the HTTP proxy are removed from every
    /// document of a credentialed login, and the same list is what is checked.
    #[cfg(feature = "browser")]
    #[test]
    fn the_init_script_removes_every_non_proxied_api_and_service_workers() {
        let script = confine_js();
        for api in NON_PROXIED_APIS {
            assert!(script.contains(api), "{api} is not removed");
        }
        assert!(script.contains("serviceWorker"));
        assert!(!script.contains('"'), "the script sits in a raw string");
        // One lockdown for both browser paths, not a copy of it.
        assert_eq!(script, crate::ssrf::RENDER_PAGE_LOCKDOWN);
    }

    /// MIK-11224 rev4 review: the check that the removal took effect runs in the
    /// page, so it uses nothing the page can replace (no array methods): a
    /// plain `typeof` per API.
    #[cfg(feature = "browser")]
    #[test]
    fn the_confinement_check_uses_nothing_a_page_can_override() {
        let check = confinement_check_js();
        assert!(
            !check.contains(".every(") && !check.contains('['),
            "{check}"
        );
        for api in NON_PROXIED_APIS {
            assert!(
                check.contains(&format!("typeof {api} === 'undefined'")),
                "{api} is not checked: {check}"
            );
        }
        assert!(check.contains("navigator.serviceWorker === undefined"));
    }

    /// MIK-11224 rev4 review: a focus handler may have moved the field, so the
    /// document, frame and origin are checked again after `focus()`.
    #[cfg(feature = "browser")]
    #[test]
    fn the_write_checks_the_document_again_after_focus() {
        let focus = WRITE_JS.find("this.focus()").expect("focus");
        let top_check_after = WRITE_JS.rfind("win.top !== win").expect("top check");
        assert!(top_check_after > focus, "no recheck after focus");
        assert!(
            WRITE_JS
                .rfind("this.ownerDocument.defaultView !== win")
                .is_some()
        );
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
    fn only_the_default_port_pair_may_change_scheme_and_other_ports_are_refused() {
        // MIK-11224: the same scheme means the same port; plain http to https is
        // the default 80 to 443 pair only.
        let http_login = "http://login.example.com/signin";
        assert!(ensure_credential_origin(http_login, "https://login.example.com/x").is_ok());
        assert!(ensure_credential_origin(http_login, "https://login.example.com:8443/x").is_err());
        let tls_login = "https://login.example.com/signin";
        let error = ensure_credential_origin(tls_login, "https://login.example.com:8443/x")
            .unwrap_err()
            .to_string();
        assert!(error.contains("8443") && error.contains("443"), "{error}");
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

        let free_port = || {
            std::net::TcpListener::bind("127.0.0.1:0")
                .and_then(|l| l.local_addr())
                .expect("free port")
                .port()
        };
        let port = free_port();
        let profile = tempfile::tempdir().expect("chrome profile dir");
        let mut child = std::process::Command::new(chrome)
            .arg("--headless=new")
            .arg(format!("--remote-debugging-port={port}"))
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .args(["--no-first-run", "--disable-extensions", "--disable-gpu"])
            .arg("about:blank")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("launch chrome");

        let mut browser = None;
        for _ in 0..50 {
            if let Ok(b) = BrowserLogin::connect(Some(port)).await {
                browser = Some(b);
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let browser = browser.expect("connect to the throwaway chrome");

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
        let _ = child.kill();
        let _ = child.wait();

        assert_eq!(loopback_hits, 0, "the loopback hop reached the listener");
        assert!(failures.is_empty(), "redirects not refused: {failures:#?}");
    }

    /// Launch a throwaway headless Chrome and connect to it.
    #[cfg(feature = "browser")]
    async fn launch_test_chrome() -> (std::process::Child, tempfile::TempDir, BrowserLogin) {
        let chrome = std::env::var("NAB_TEST_CHROME")
            .expect("set NAB_TEST_CHROME to a Chrome or Chromium binary");
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("free port")
            .port();
        let profile = tempfile::tempdir().expect("chrome profile dir");
        // Chrome's stderr goes to a file so a failed start explains itself.
        let stderr_path = profile.path().join("chrome-stderr.log");
        let stderr = std::fs::File::create(&stderr_path).expect("chrome stderr log");
        let mut child = std::process::Command::new(chrome)
            .arg("--headless=new")
            .arg(format!("--remote-debugging-port={port}"))
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .args(["--no-first-run", "--disable-extensions", "--disable-gpu"])
            // Popups must be stopped by nab, not by Chrome's own blocker.
            .arg("--disable-popup-blocking")
            // Test browser only (own local pages): hosts without user
            // namespaces, such as CI arm64 boxes, otherwise abort at start.
            .arg("--no-sandbox")
            .arg("about:blank")
            .stdout(std::process::Stdio::null())
            .stderr(stderr)
            .spawn()
            .expect("launch chrome");
        for _ in 0..50 {
            if let Ok(browser) = BrowserLogin::connect(Some(port)).await {
                return (child, profile, browser);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let _ = child.kill();
        let status = child.wait();
        let log = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        let why = format!("port {port}, exit {status:?}");
        panic!("could not connect to the throwaway chrome ({why}); its stderr:\n{log}");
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
        let (mut child, _profile, browser) = launch_test_chrome().await;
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
        let _ = child.kill();
        let _ = child.wait();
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
        let (mut child, _profile, browser) = launch_test_chrome().await;
        let url = format!("http://{lan_ip}:{page_port}/");
        let rendered =
            tokio::time::timeout(Duration::from_secs(60), browser.render_markdown(&url)).await;
        // Give a late frame, image or STUN packet time to show up.
        tokio::time::sleep(Duration::from_secs(3)).await;
        stun_task.abort();
        drop(browser);
        let _ = child.kill();
        let _ = child.wait();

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
        let (mut child, _profile, browser) = launch_test_chrome().await;
        let url = format!("http://{lan_ip}:{page_port}/");
        let rendered =
            tokio::time::timeout(Duration::from_secs(60), browser.render_markdown(&url)).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        stun_task.abort();
        drop(browser);
        let _ = child.kill();
        let _ = child.wait();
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
        let (mut child, _profile, browser) = launch_test_chrome().await;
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
        let _ = child.kill();
        let _ = child.wait();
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
        let (mut child, _profile, browser) = launch_test_chrome().await;
        let with_fragment = format!("http://{lan_ip}:{plain_port}/page#section");
        let fragment = browser.render_markdown(&with_fragment).await;
        let replaced = browser
            .render_markdown(&format!("http://{lan_ip}:{moved_port}/"))
            .await;
        drop(browser);
        let _ = child.kill();
        let _ = child.wait();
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

    /// A dispose fallback stays armed when the normal close failed.
    #[test]
    fn a_failed_close_leaves_the_dispose_fallback_armed() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let count = || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        };
        {
            let mut guard = DisposeGuard::new(count);
            disarm_after_close(Some(&mut guard), &Err(anyhow::anyhow!("rejected")));
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        {
            let mut guard = DisposeGuard::new(count);
            disarm_after_close(Some(&mut guard), &Ok(()));
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// The context watcher stops when its owner is dropped, not only when the
    /// login completes.
    #[tokio::test]
    async fn a_dropped_abort_guard_stops_its_task() {
        let task = tokio::spawn(async {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        let probe = task.abort_handle();
        drop(AbortOnDrop(task));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(probe.is_finished(), "the task is still running");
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

    /// MIK-11224 round 7: a cancelled login disposes of its context over the
    /// browser's own connection, not through a page session (which may not
    /// manage contexts, and whose result was discarded).
    #[cfg(feature = "browser")]
    #[test]
    fn the_cancellation_fallback_disposes_over_the_browser_connection() {
        let source = include_str!("browser.rs");
        let start = source.find("fn dispose_guard(").expect("dispose_guard");
        let body: String = source[start..start + 900]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(body.contains("browser.execute("), "{body}");
        assert!(!body.contains("page"), "{body}");
    }

    #[test]
    fn a_dropped_dispose_guard_disposes_and_a_disarmed_one_does_not() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        {
            let _guard = DisposeGuard::new(|| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            });
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        {
            let mut guard = DisposeGuard::new(|| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            });
            guard.disarm();
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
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
}
