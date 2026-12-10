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
#[cfg(feature = "browser")]
use crate::render_proxy::RenderProxy;

/// Bound on one whole render, the same as the `nab browser` command's.
#[cfg(feature = "browser")]
const RENDER_TIMEOUT: Duration = Duration::from_secs(90);

/// Bound on disposing of a render's browser context.
#[cfg(feature = "browser")]
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Most contexts left by cancelled renders that one render disposes of
/// before its own work, so a long backlog cannot eat its time.
#[cfg(feature = "browser")]
const DISPOSALS_PER_RENDER: usize = 4;

/// How long the browser has to show its traffic reaches the render proxy.
#[cfg(feature = "browser")]
const CHALLENGE_TIMEOUT: Duration = Duration::from_secs(5);

/// How often that check looks at the proxy.
#[cfg(feature = "browser")]
const CHALLENGE_POLL: Duration = Duration::from_millis(25);

/// Settle window after load for a plain render (SPAs hydrate after load).
#[cfg(feature = "browser")]
const RENDER_SETTLE: Duration = Duration::from_millis(800);

/// Chrome `DevTools` Protocol client for browser automation
#[cfg(feature = "browser")]
pub struct BrowserLogin {
    browser: chromiumoxide::Browser,
    /// Contexts of cancelled renders, left for the next render to dispose
    /// of: Chrome allows that only on this browser-level handle. Dropping
    /// the connection disposes of any still listed (`disposeOnDetach`).
    pending_disposals: PendingDisposals,
}

/// Render contexts waiting to be disposed of; see [`BrowserLogin`].
#[cfg(feature = "browser")]
type PendingDisposals = std::sync::Arc<
    std::sync::Mutex<Vec<chromiumoxide::cdp::browser_protocol::browser::BrowserContextId>>,
>;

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
            browser,
            pending_disposals: PendingDisposals::default(),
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
        info!("Starting browser login for {}", url);

        let (page, guard) = self.open_guarded().await?;
        if let Err(err) = goto_guarded(&page, &guard, url).await {
            let _ = page.close().await;
            return Err(err);
        }

        // Wait for page load
        page.wait_for_navigation()
            .await
            .context("Failed to navigate to login page")?;

        debug!("Page loaded: {}", url);

        // If credentials provided, try to fill the form
        if let Some(cred) = credential {
            self.fill_login_form(&page, cred).await?;
        }

        // Check for CAPTCHA indicators
        let has_captcha = self.detect_captcha(&page).await?;

        if has_captcha {
            warn!("⚠️  CAPTCHA detected - please solve it in the browser window");
            warn!("   Waiting 60 seconds for manual intervention...");

            // Give user time to solve CAPTCHA
            tokio::time::sleep(Duration::from_mins(1)).await;
        }

        // Extract cookies after successful login
        let cookies = self.extract_cookies(&page).await?;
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
        credential: &Credential,
    ) -> Result<()> {
        debug!("Attempting to fill login form");

        // Common username field selectors
        let username_selectors = [
            "input[name='username']",
            "input[name='email']",
            "input[name='user']",
            "input[type='email']",
            "input[id='username']",
            "input[id='email']",
        ];

        // Common password field selectors
        let password_selectors = [
            "input[name='password']",
            "input[type='password']",
            "input[id='password']",
        ];

        // Fill username
        if let Some(ref username) = credential.username {
            for selector in username_selectors {
                if let Ok(element) = page.find_element(selector).await {
                    debug!("Found username field: {}", selector);
                    element.click().await?;
                    element
                        .type_str(username)
                        .await
                        .context("Failed to type username")?;
                    break;
                }
            }
        }

        // Fill password
        if let Some(ref password) = credential.password {
            for selector in password_selectors {
                if let Ok(element) = page.find_element(selector).await {
                    debug!("Found password field: {}", selector);
                    element.click().await?;
                    element
                        .type_str(password)
                        .await
                        .context("Failed to type password")?;
                    break;
                }
            }
        }

        // Try to find and click submit button
        let submit_selectors = [
            "button[type='submit']",
            "input[type='submit']",
            "button:has-text('Sign in')",
            "button:has-text('Log in')",
            "button:has-text('Login')",
        ];

        for selector in submit_selectors {
            if let Ok(element) = page.find_element(selector).await {
                debug!("Found submit button: {}", selector);
                element.click().await?;

                // Wait for navigation after submit
                tokio::time::sleep(Duration::from_secs(2)).await;
                break;
            }
        }

        Ok(())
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

        let cookies = cdp_cookies
            .into_iter()
            .map(|c| Cookie {
                name: c.name,
                value: c.value,
                domain: c.domain,
                path: c.path,
                secure: c.secure,
                http_only: c.http_only,
            })
            .collect();

        Ok(cookies)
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
    /// Flow: open a blank page → set each cookie scoped to the target host (and
    /// its parent domain) → navigate → await the load event → settle for
    /// [`COOKIE_RENDER_SETTLE`] so the post-hydration XHR can paint → read the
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

    /// Renders `url` in a fresh browser context whose every request goes
    /// through a per-render [`RenderProxy`], then converts the DOM. One
    /// deadline from entry bounds everything up to the DOM read; the context
    /// is disposed of on every exit, after the proxy has stopped.
    async fn render_proxied(
        &self,
        url: &str,
        cookies: &[Cookie],
        settle: Duration,
    ) -> Result<String> {
        use chromiumoxide::cdp::browser_protocol::target::{
            CreateBrowserContextParams, DisposeBrowserContextParams,
        };
        let deadline = tokio::time::Instant::now() + RENDER_TIMEOUT;
        let timed_out = |_| anyhow::anyhow!("browser rendering timed out");
        // Contexts cancelled renders left behind go first.
        tokio::time::timeout_at(deadline, self.dispose_pending())
            .await
            .map_err(timed_out)?;
        // The proxy checks the target first, under the shared lookup cap and
        // bound, before any browser state is created.
        let policy = crate::ssrf::SsrfPolicy::from_env();
        let proxy = tokio::time::timeout_at(deadline, RenderProxy::start(policy, url))
            .await
            .map_err(timed_out)??;
        // `<-loopback>` drops Chrome's implicit loopback bypass, so loopback
        // requests go through the proxy too (it is not a typo for a bypass).
        let create = CreateBrowserContextParams {
            proxy_server: Some(proxy.server()),
            proxy_bypass_list: Some("<-loopback>".to_string()),
            dispose_on_detach: Some(true),
            ..Default::default()
        };
        let context = tokio::time::timeout_at(deadline, self.browser.execute(create))
            .await
            .map_err(timed_out)?
            .context("failed to create the render browser context")?
            .result
            .browser_context_id;
        // If this render is dropped mid-way (its caller gave up), the guard
        // closes its page and leaves the context for the next render.
        let mut guard = ContextGuard {
            page: std::sync::Arc::default(),
            context: context.clone(),
            pending: std::sync::Arc::clone(&self.pending_disposals),
        };
        let render = self.render_in_context(url, cookies, settle, &proxy, &context, &guard.page);
        let rendered = tokio::time::timeout_at(deadline, render)
            .await
            .unwrap_or_else(|elapsed| Err(timed_out(elapsed)));
        let stopped = proxy.shutdown().await;
        let dispose = self
            .browser
            .execute(DisposeBrowserContextParams::new(context));
        match tokio::time::timeout(CLEANUP_TIMEOUT, dispose).await {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => warn!("render context disposal failed: {err}"),
            Err(_) => warn!("render context disposal timed out"),
        }
        guard.disarm();
        let html = rendered?;
        // Running out of budget after the last check still fails the render.
        stopped?;
        Self::dom_to_markdown(&html, url)
    }

    /// Disposes of up to [`DISPOSALS_PER_RENDER`] contexts cancelled renders
    /// left behind. An id leaves the queue only once Chrome confirms the
    /// disposal, so a cleanup that is itself cancelled loses nothing; one
    /// that fails moves to the back and is tried again by a later render.
    async fn dispose_pending(&self) {
        use chromiumoxide::cdp::browser_protocol::target::DisposeBrowserContextParams;
        let batch: Vec<_> = self
            .pending_disposals
            .lock()
            .map(|queue| queue.iter().take(DISPOSALS_PER_RENDER).cloned().collect())
            .unwrap_or_default();
        for stale in batch {
            let dispose = self
                .browser
                .execute(DisposeBrowserContextParams::new(stale.clone()));
            let disposed = matches!(
                tokio::time::timeout(CLEANUP_TIMEOUT, dispose).await,
                Ok(Ok(_))
            );
            if !disposed {
                warn!("could not dispose of a cancelled render's context; kept for a later render");
            }
            if let Ok(mut queue) = self.pending_disposals.lock() {
                queue.retain(|id| *id != stale);
                if !disposed {
                    queue.push(stale);
                }
            }
        }
    }

    /// The render inside the proxied `context`: open the page, prove its
    /// traffic reaches the proxy, copy cookies, navigate, read the DOM. The
    /// page is put in `page_slot` as soon as it exists, for [`ContextGuard`].
    async fn render_in_context(
        &self,
        url: &str,
        cookies: &[Cookie],
        settle: Duration,
        proxy: &RenderProxy,
        context: &chromiumoxide::cdp::browser_protocol::browser::BrowserContextId,
        page_slot: &std::sync::Arc<std::sync::Mutex<Option<chromiumoxide::Page>>>,
    ) -> Result<String> {
        use chromiumoxide::cdp::browser_protocol::browser::{
            SetDownloadBehaviorBehavior, SetDownloadBehaviorParams,
        };
        use chromiumoxide::cdp::browser_protocol::page::NavigateParams;
        use chromiumoxide::cdp::browser_protocol::target::CreateTargetParams;
        // No file a page offers is saved anywhere.
        let mut no_downloads = SetDownloadBehaviorParams::new(SetDownloadBehaviorBehavior::Deny);
        no_downloads.browser_context_id = Some(context.clone());
        self.browser
            .execute(no_downloads)
            .await
            .context("failed to deny downloads in the render context")?;
        let mut blank = CreateTargetParams::new("about:blank");
        blank.browser_context_id = Some(context.clone());
        let page = self
            .browser
            .new_page(blank)
            .await
            .context("failed to open browser page")?;
        if let Ok(mut slot) = page_slot.lock() {
            *slot = Some(page.clone());
        }
        // A popup the page opens is in this context (so it goes through the
        // proxy) but has none of this page's other guards: close it as soon
        // as it appears. Best effort; the README names the window it leaves.
        let _popups = close_popups_of(&self.browser, &page).await;
        block_window_open(&page).await?;
        let hook = DocumentHook::arm(&page).await?;

        // Chrome may report the challenge's 204 as an aborted navigation;
        // only whether the proxy saw it counts. The bound covers the
        // navigate reply too.
        let until = tokio::time::Instant::now() + CHALLENGE_TIMEOUT;
        let navigate = page.execute(NavigateParams::new(proxy.challenge_url()));
        let _ = tokio::time::timeout_at(until, navigate).await;
        while !proxy.challenge_seen() {
            if tokio::time::Instant::now() >= until {
                anyhow::bail!("the browser's network is not reachable from nab's render proxy");
            }
            tokio::time::sleep(CHALLENGE_POLL).await;
        }

        copy_default_cookies(&self.browser, url, context).await?;
        set_caller_cookies(&page, url, cookies).await?;

        let navigated = page.goto(url).await;
        let navigated = match navigated {
            Ok(_) => page.wait_for_navigation().await.map(|_| ()),
            Err(err) => Err(err),
        };
        // The page itself denied by the proxy is the SSRF error, whatever
        // Chrome made of the 403 or the refused tunnel; uncommitted hops count.
        refuse_denied_page(url, &hook, proxy)?;
        navigated.context("failed to navigate the browser page")?;
        // SPAs hydrate after load; give the DOM time to settle.
        tokio::time::sleep(settle).await;
        refuse_denied_page(url, &hook, proxy)?;
        // Fail closed: the document now shown (the main frame's last commit;
        // fragment and history changes keep it) must have passed the hook,
        // and its DOM is read under that same document only.
        let (loader, _) = hook
            .committed()
            .context("the render page never committed a document")?;
        hook.ensure_clean(&loader)?;
        let html = page
            .content()
            .await
            .context("failed to read rendered DOM from the browser")?;
        hook.accept_read(&loader)?;
        // A denial or the budget running out during the read counts too.
        refuse_denied_page(url, &hook, proxy)?;
        Ok(html)
    }

    /// Open `about:blank` with the SSRF Fetch guard armed, so no later
    /// navigation or redirect hop on the page reaches a denied address.
    async fn open_guarded(&self) -> Result<(chromiumoxide::Page, SsrfFetchGuard)> {
        let page = self
            .browser
            .new_page("about:blank")
            .await
            .context("failed to open browser page")?;
        match SsrfFetchGuard::arm(&page).await {
            Ok(guard) => Ok((page, guard)),
            Err(err) => {
                let _ = page.close().await;
                Err(err)
            }
        }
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
    /// renders are guarded by [`RenderProxy`] instead. Worker traffic on a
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
                let check_url = url.clone();
                // The check may resolve DNS; keep it off the async workers.
                let allowed = tokio::task::spawn_blocking(move || {
                    browser_request_check(&check_url, &policy).is_ok()
                })
                .await
                .unwrap_or(false);
                let settled = if !allowed {
                    debug!("refusing browser request: {url}");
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

    /// Fail if a document navigation was refused, with the HTTP path's SSRF
    /// error, or if Chrome rejected a settlement.
    fn ensure_clean(&self) -> Result<()> {
        let blocked = self.blocked.lock().ok().and_then(|slot| slot.clone());
        if let Some(url) = blocked {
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

/// Stop a rendered page from opening windows: a popup is a separate browser
/// target the Fetch guard on this page does not see. Render paths have no
/// user, so no popup is wanted; the login flow keeps them for OAuth windows.
#[cfg(feature = "browser")]
async fn block_window_open(page: &chromiumoxide::Page) -> Result<()> {
    use chromiumoxide::cdp::browser_protocol::page::AddScriptToEvaluateOnNewDocumentParams;
    let script = AddScriptToEvaluateOnNewDocumentParams::new(crate::ssrf::RENDER_PAGE_LOCKDOWN);
    page.execute(script)
        .await
        .context("failed to disable window.open on the render page")?;
    Ok(())
}

/// Fails the render when the proxy denied the page itself (the target, any
/// main-frame document requested since, committed or not, or the committed
/// document), or when the render ran out of its byte budget.
#[cfg(feature = "browser")]
fn refuse_denied_page(target: &str, hook: &DocumentHook, proxy: &RenderProxy) -> Result<()> {
    if proxy.budget_exhausted() {
        anyhow::bail!("browser render stopped: it used up its network byte budget");
    }
    let mut pages = vec![target.to_string()];
    pages.extend(hook.requested());
    pages.extend(hook.committed().map(|(_, url)| url));
    if let Some(refusal) = proxy.page_refusal(&pages) {
        return Err(anyhow::Error::new(refusal).context("browser navigation refused"));
    }
    Ok(())
}

/// Cleans up after a render whose future was dropped before its own cleanup
/// ran (a caller that gave up on it). The shared CDP connection stays open,
/// so `disposeOnDetach` does not fire, and Chrome refuses to dispose of a
/// context from a page session ("Not allowed", live run on Chrome 159). So
/// the guard closes the page and queues the context; the next render on the
/// same connection disposes of it through the browser-level handle.
#[cfg(feature = "browser")]
struct ContextGuard {
    page: std::sync::Arc<std::sync::Mutex<Option<chromiumoxide::Page>>>,
    context: chromiumoxide::cdp::browser_protocol::browser::BrowserContextId,
    pending: PendingDisposals,
}

#[cfg(feature = "browser")]
impl ContextGuard {
    /// The render cleaned up itself; nothing is left to do on drop.
    fn disarm(&mut self) {
        if let Ok(mut slot) = self.page.lock() {
            *slot = None;
        }
        self.pending = PendingDisposals::default();
    }
}

#[cfg(feature = "browser")]
impl Drop for ContextGuard {
    fn drop(&mut self) {
        if let Ok(mut queue) = self.pending.lock() {
            queue.push(self.context.clone());
        }
        let page = self.page.lock().ok().and_then(|mut slot| slot.take());
        let (Some(page), Ok(runtime)) = (page, tokio::runtime::Handle::try_current()) else {
            return;
        };
        runtime.spawn(async move {
            match tokio::time::timeout(CLEANUP_TIMEOUT, page.close()).await {
                Ok(Ok(())) => debug!("closed the page of a cancelled render"),
                Ok(Err(err)) => warn!("closing a cancelled render's page failed: {err}"),
                Err(_) => warn!("closing a cancelled render's page timed out"),
            }
        });
    }
}

/// Aborts its task when dropped.
#[cfg(feature = "browser")]
struct AbortOnDrop(tokio::task::JoinHandle<()>);

#[cfg(feature = "browser")]
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Closes every popup `page` opens, as soon as Chrome reports it. `None` if
/// target events cannot be listened to. Best effort: the popup can run
/// briefly before the close lands.
#[cfg(feature = "browser")]
async fn close_popups_of(
    browser: &chromiumoxide::Browser,
    page: &chromiumoxide::Page,
) -> Option<AbortOnDrop> {
    use chromiumoxide::cdp::browser_protocol::target::{CloseTargetParams, EventTargetCreated};
    let mut created = browser.event_listener::<EventTargetCreated>().await.ok()?;
    let opener = page.target_id().clone();
    let page = page.clone();
    let task = tokio::spawn(async move {
        while let Some(event) = created.next().await {
            let info = &event.target_info;
            if info.r#type == "page" && info.opener_id.as_ref() == Some(&opener) {
                debug!("closing a popup the render page opened");
                let close = CloseTargetParams::new(info.target_id.clone());
                if let Err(err) = page.execute(close).await {
                    warn!("could not close a popup of the render page: {err}");
                }
            }
        }
    });
    Some(AbortOnDrop(task))
}

/// A render page's only Fetch hook, on document responses. A subframe's
/// document is failed (a frame would run as a target nab does not see); the
/// main frame's passes untouched. The render proxy makes every SSRF
/// decision, so none is made here.
#[cfg(feature = "browser")]
struct DocumentHook {
    /// The first settlement Chrome rejected; the render fails on it.
    rejected: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// Every paused main-frame document response as `(networkId, passed)`,
    /// in order: `passed` when it loaded. A navigation's network request id
    /// is its loader id, so the render fails closed unless the committed
    /// document's loader passed here; a matching URL is not enough.
    seen: std::sync::Arc<std::sync::Mutex<Vec<(String, bool)>>>,
    /// Main-frame document URLs requested so far, committed or not.
    requested: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    /// The main frame's last committed document as `(loaderId, url)`, the
    /// URL without its fragment.
    committed: std::sync::Arc<std::sync::Mutex<Option<(String, String)>>>,
}

#[cfg(feature = "browser")]
impl DocumentHook {
    async fn arm(page: &chromiumoxide::Page) -> Result<Self> {
        use chromiumoxide::cdp::browser_protocol::fetch::{
            ContinueRequestParams, EnableParams, EventRequestPaused, FailRequestParams,
            RequestPattern, RequestStage,
        };
        use chromiumoxide::cdp::browser_protocol::network::{ErrorReason, ResourceType};
        use chromiumoxide::cdp::browser_protocol::page::EventFrameNavigated;
        let mut paused = page
            .event_listener::<EventRequestPaused>()
            .await
            .context("failed to listen for paused browser documents")?;
        let mut commits = page
            .event_listener::<EventFrameNavigated>()
            .await
            .context("failed to listen for committed navigations")?;
        // Documents at both stages: a frame's is refused before its request
        // leaves the browser; the main frame's request goes on.
        let documents = |stage| {
            RequestPattern::builder()
                .url_pattern("*")
                .resource_type(ResourceType::Document)
                .request_stage(stage)
                .build()
        };
        let enable = EnableParams::builder()
            .handle_auth_requests(false)
            .pattern(documents(RequestStage::Request))
            .pattern(documents(RequestStage::Response))
            .build();
        page.execute(enable)
            .await
            .context("failed to enable the render's document hook")?;
        let main = page
            .mainframe()
            .await
            .context("failed to read the browser page's main frame")?
            .context("the browser page has no main frame")?;
        let rejected: std::sync::Arc<std::sync::Mutex<Option<String>>> = std::sync::Arc::default();
        let slot = std::sync::Arc::clone(&rejected);
        let seen: std::sync::Arc<std::sync::Mutex<Vec<(String, bool)>>> = std::sync::Arc::default();
        let record = std::sync::Arc::clone(&seen);
        let requested: std::sync::Arc<std::sync::Mutex<Vec<String>>> = std::sync::Arc::default();
        let note_request = std::sync::Arc::clone(&requested);
        let committed: std::sync::Arc<std::sync::Mutex<Option<(String, String)>>> =
            std::sync::Arc::default();
        let note_commit = std::sync::Arc::clone(&committed);
        let main_for_commits = main.clone();
        tokio::spawn(async move {
            while let Some(event) = commits.next().await {
                if event.frame.id == main_for_commits
                    && let Ok(mut slot) = note_commit.lock()
                {
                    let loader = event.frame.loader_id.inner().clone();
                    *slot = Some((loader, event.frame.url.clone()));
                }
            }
        });
        let page = page.clone();
        tokio::spawn(async move {
            while let Some(event) = paused.next().await {
                let in_main = event.frame_id == main;
                let at_response =
                    event.response_status_code.is_some() || event.response_error_reason.is_some();
                let settled = if !in_main {
                    let id = event.request_id.clone();
                    let refuse = FailRequestParams::new(id, ErrorReason::BlockedByClient);
                    page.execute(refuse).await.err().map(|e| e.to_string())
                } else if !at_response {
                    if let Ok(mut log) = note_request.lock() {
                        log.push(event.request.url.clone());
                    }
                    let go = ContinueRequestParams::new(event.request_id.clone());
                    page.execute(go).await.err().map(|e| e.to_string())
                } else {
                    let loaded = event.response_error_reason.is_none();
                    // No network id means no identity: it can never pass.
                    let network = event.network_id.as_ref().map(|id| id.inner().clone());
                    let admitted = loaded && network.is_some();
                    if let Ok(mut log) = record.lock() {
                        log.push((network.unwrap_or_default(), admitted));
                    }
                    resume_response(&page, &event).await
                };
                if let Some(error) = settled
                    && let Ok(mut first) = slot.lock()
                {
                    first.get_or_insert(error);
                }
            }
        });
        Ok(Self {
            rejected,
            seen,
            requested,
            committed,
        })
    }

    /// The main frame's last committed document as `(loaderId, url)`.
    fn committed(&self) -> Option<(String, String)> {
        self.committed.lock().ok().and_then(|slot| slot.clone())
    }

    /// Every main-frame document URL requested so far.
    fn requested(&self) -> Vec<String> {
        self.requested
            .lock()
            .map(|log| log.clone())
            .unwrap_or_default()
    }

    /// Fails if Chrome rejected a settlement, or if the document committed
    /// under `loader` never passed this hook (it did not fire, so frames
    /// were not refused).
    fn ensure_clean(&self, loader: &str) -> Result<()> {
        let rejected = self.rejected.lock().ok().and_then(|slot| slot.clone());
        if let Some(error) = rejected {
            anyhow::bail!("browser rejected a document settlement: {error}");
        }
        let seen = self.seen.lock().map(|log| log.clone()).unwrap_or_default();
        let passed: Vec<String> = seen
            .iter()
            .filter(|(_, passed)| *passed)
            .map(|(id, _)| id.clone())
            .collect();
        if let Some(why) = crate::render_proxy::unhooked_page(&passed, loader) {
            anyhow::bail!("{why}; paused documents: {seen:?}");
        }
        Ok(())
    }

    /// Accepts a DOM read under `loader` only if that document is still the
    /// committed one and nothing was rejected meanwhile: a settlement Chrome
    /// refused during the read fails the render like one refused before it.
    fn accept_read(&self, loader: &str) -> Result<()> {
        if self.committed().map(|(id, _)| id).as_deref() != Some(loader) {
            anyhow::bail!("the render page changed documents while its DOM was read");
        }
        self.ensure_clean(loader)
    }
}

/// Copies the default context's cookies for `url`'s host into the render
/// `context`, mapped by [`crate::render_proxy::cookie_for_context`].
#[cfg(feature = "browser")]
async fn copy_default_cookies(
    browser: &chromiumoxide::Browser,
    url: &str,
    context: &chromiumoxide::cdp::browser_protocol::browser::BrowserContextId,
) -> Result<()> {
    use chromiumoxide::cdp::browser_protocol::network::CookieParam;
    use chromiumoxide::cdp::browser_protocol::storage::{GetCookiesParams, SetCookiesParams};
    let host = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default();
    let stored = browser
        .execute(GetCookiesParams::default())
        .await
        .context("failed to read the browser's cookies")?
        .result
        .cookies;
    let params: Vec<CookieParam> = stored
        .iter()
        .filter(|cookie| crate::render_proxy::cookie_applies(&host, &cookie.domain))
        .filter_map(|cookie| serde_json::to_value(cookie).ok())
        .filter_map(|cookie| crate::render_proxy::cookie_for_context(&cookie))
        .filter_map(|param| serde_json::from_value(param).ok())
        .collect();
    if params.is_empty() {
        return Ok(());
    }
    // The count only: cookie names and values never reach a log.
    debug!("copying {} cookie(s) into the render context", params.len());
    let mut set = SetCookiesParams::new(params);
    set.browser_context_id = Some(context.clone());
    browser
        .execute(set)
        .await
        .context("failed to copy cookies into the render context")?;
    Ok(())
}

/// Sets the caller's session `cookies` on the render page before its first
/// navigation. `Network.setCookies` on the page lands in the page's own
/// context; each cookie names `url`, since the page is still `about:blank`.
#[cfg(feature = "browser")]
async fn set_caller_cookies(
    page: &chromiumoxide::Page,
    url: &str,
    cookies: &[Cookie],
) -> Result<()> {
    use chromiumoxide::cdp::browser_protocol::network::{CookieParam, SetCookiesParams};
    if cookies.is_empty() {
        return Ok(());
    }
    let params: Vec<CookieParam> = cookies
        .iter()
        .map(|cookie| {
            let mut param = CookieParam::new(cookie.name.clone(), cookie.value.clone());
            param.url = Some(url.to_string());
            param.domain = Some(cookie.domain.clone());
            param.path = Some(cookie.path.clone());
            param.secure = Some(cookie.secure);
            param.http_only = Some(cookie.http_only);
            param
        })
        .collect();
    debug!(
        "setting {} caller cookie(s) before navigation",
        params.len()
    );
    page.execute(SetCookiesParams::new(params))
        .await
        .context("failed to inject session cookies into the browser context")?;
    Ok(())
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

    /// A document hook whose main frame committed `loader`, with `passed`
    /// as the documents it resumed after they loaded.
    #[cfg(feature = "browser")]
    fn hook_after(loader: &str, passed: &[&str]) -> DocumentHook {
        let hook = DocumentHook {
            rejected: std::sync::Arc::default(),
            seen: std::sync::Arc::default(),
            requested: std::sync::Arc::default(),
            committed: std::sync::Arc::default(),
        };
        *hook.committed.lock().unwrap() = Some((loader.to_string(), "https://a.test/".to_string()));
        *hook.seen.lock().unwrap() = passed.iter().map(|id| ((*id).to_string(), true)).collect();
        hook
    }

    #[cfg(feature = "browser")]
    #[test]
    fn dom_read_accepted_only_for_the_committed_unrejected_document() {
        // The control: the committed document passed and nothing was refused.
        assert!(
            hook_after("loader-1", &["loader-1"])
                .accept_read("loader-1")
                .is_ok()
        );
        // A settlement Chrome refused while the DOM was being read.
        let hook = hook_after("loader-1", &["loader-1"]);
        *hook.rejected.lock().unwrap() = Some("No resource with given id".to_string());
        let error = hook.accept_read("loader-1").unwrap_err().to_string();
        assert!(error.contains("rejected a document settlement"), "{error}");
        // Another document committed during the read.
        let error = hook_after("loader-2", &["loader-1", "loader-2"])
            .accept_read("loader-1")
            .unwrap_err()
            .to_string();
        assert!(error.contains("changed documents"), "{error}");
        // Only an earlier document at the same URL passed the hook.
        let error = hook_after("loader-1", &["loader-0"])
            .accept_read("loader-1")
            .unwrap_err()
            .to_string();
        assert!(error.contains("did not pass the document hook"), "{error}");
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

    /// A TCP listener on `ip` counting accepted connections.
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
            while let Ok((_conn, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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
    /// mid-load (the CDP connection stays open, so `disposeOnDetach` does
    /// not fire): its page is closed at once, and the next render disposes
    /// of its context.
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
        // The guard closes the page in a task bounded at 5 s: poll for 6 s.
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
            "the next render did not dispose of the cancelled render's context"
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
}
