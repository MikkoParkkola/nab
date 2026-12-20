//! Auto-login orchestration
//!
//! Combines form detection, credential retrieval, and OTP handling
//! to automate login flows.

use anyhow::{Context, Result};
use tracing::{debug, info, warn};

use crate::auth::{Credential, HostCheck, OnePasswordAuth, OtpRetriever, SavedLogin, host_of};
use crate::form::{Form, PasswordInput};
use crate::http_client::{AcceleratedClient, read_text_capped};
use crate::js_engine::JsEngine;

/// Login flow orchestrator
pub struct LoginFlow {
    client: AcceleratedClient,
    one_password: Option<OnePasswordAuth>,
    login: Option<SavedLogin>,
    cookie_header: Option<String>,
    #[cfg(feature = "browser")]
    use_browser: bool,
}

impl LoginFlow {
    /// Create a new login flow
    pub fn new(
        client: AcceleratedClient,
        use_1password: bool,
        cookie_header: Option<String>,
    ) -> Self {
        let one_password = if use_1password {
            Some(OnePasswordAuth::new(None))
        } else {
            None
        };

        Self {
            client,
            one_password,
            login: None,
            // A header with no name=value pair is no session: it is dropped
            // here, so nothing is imported or replayed for it.
            cookie_header: cookie_header.filter(|header| ensure_cookie_pair(header).is_ok()),
            #[cfg(feature = "browser")]
            use_browser: false,
        }
    }

    /// Log in with this login instead of looking one up. Without it the flow
    /// does its own lookup, which may pick a different item than the one a
    /// caller already checked or had the user choose.
    #[must_use]
    pub fn with_login(mut self, login: SavedLogin) -> Self {
        self.login = Some(login);
        self
    }

    /// The preset login, else the best exact-host 1Password match for `url`.
    fn resolve_login(&self, url: &str) -> Result<Option<SavedLogin>> {
        if let Some(ref login) = self.login {
            login.ensure_matched_for(url)?;
            return Ok(Some(login.clone()));
        }
        match self.one_password {
            Some(ref op) => Ok(pick_login(op.get_all_logins_for_url(url)?)),
            None => Ok(None),
        }
    }

    /// Enable browser-based login (requires browser feature)
    #[cfg(feature = "browser")]
    #[must_use]
    pub fn with_browser(mut self, enable: bool) -> Self {
        self.use_browser = enable;
        self
    }

    /// Execute login flow
    ///
    /// 1. Fetch login page
    /// 2. Detect login form
    /// 3. Get credentials from 1Password
    /// 4. Fill and submit form
    /// 5. Handle MFA if needed
    /// 6. Return final page
    pub async fn login(&self, url: &str) -> Result<LoginResult> {
        Ok(self.login_with_response(url).await?.0)
    }

    /// [`Self::login`] that also says what the final page answered with
    /// ([`LoginResponse`]), for a command that reports the status, the type and
    /// the size of the page it printed.
    #[doc(hidden)]
    #[allow(clippy::too_many_lines)] // Complex login flow; splitting would obscure the flow
    pub async fn login_with_response(&self, url: &str) -> Result<(LoginResult, LoginResponse)> {
        // Use browser-based login if enabled
        #[cfg(feature = "browser")]
        if self.use_browser {
            return self.browser_login(url).await;
        }

        // A client nab did not build cannot carry the password: refuse before
        // any request, so nothing is fetched or sent on an unknown path.
        self.client.ensure_can_submit_credentials()?;

        info!("Starting login flow for {}", bare_url(url));
        self.join_supplied_cookies(url);

        // Step 1: Fetch the login page on the checked transport. Once any hop
        // of the flow is HTTPS, secrets never go over HTTP.
        debug!("Fetching login page...");
        let page = fetch_checked(&self.client, url, RedirectScope::OwnOrigin).await?;
        let (response, transport) = (page.response, page.transport);
        let page_url = response.url().to_string();
        let page_html = read_text_capped(response).await?;

        // Step 2: Detect CAPTCHA / SPA before form detection
        let captcha = Self::detect_captcha(&page_html);
        let is_spa = Self::detect_spa(&page_html);

        // Step 3: Detect login form
        debug!("Detecting login form...");
        let form_result =
            Form::find_login_form_with_passwords(&page_html).context("Failed to parse forms")?;

        // If no form found, try QuickJS execution for SPA forms
        let (mut form, passwords) = if let Some(found) = form_result {
            found
        } else {
            // Check if page has inline scripts that might render forms
            let has_inline_scripts = Self::has_inline_scripts(&page_html);

            if has_inline_scripts && is_spa {
                info!(
                    "No static form found, but inline scripts detected. Attempting QuickJS execution..."
                );

                // Try to execute inline scripts and extract rendered DOM
                match JsEngine::new() {
                    Ok(js_engine) => {
                        match js_engine.execute_and_extract_forms(&page_html) {
                            Ok(rendered_html) => {
                                debug!("QuickJS execution completed, re-parsing for forms...");

                                // Try to find form in rendered HTML
                                if let Ok(Some(rendered)) =
                                    Form::find_login_form_with_passwords(&rendered_html)
                                {
                                    info!("✓ Found login form after JavaScript execution");
                                    rendered
                                } else {
                                    warn!(
                                        "JavaScript executed but no login form found in rendered output"
                                    );

                                    // Try cookie-based auth as fallback
                                    if self.cookie_header.is_some() {
                                        info!("Attempting cookie-based authentication instead...");
                                        return self.cookie_auth_fallback(url, transport).await;
                                    }

                                    // A browser login starts from an https URL only.
                                    #[cfg(feature = "browser")]
                                    if is_https(url) {
                                        anyhow::bail!(
                                            "No login form found (SPA detected, JavaScript executed).\n\
                                             💡 Try browser-based login: nab login <url> --browser\n\
                                             💡 Or log in via your browser, then use: nab fetch <url> --cookies brave"
                                        );
                                    }
                                    anyhow::bail!(
                                        "No login form found (SPA detected, JavaScript executed).\n\
                                         💡 Log in via your browser, then use: nab fetch <url> --cookies brave"
                                    );
                                }
                            }
                            Err(e) => {
                                warn!("JavaScript execution failed: {}", e);

                                // Try cookie-based auth as fallback
                                if self.cookie_header.is_some() {
                                    info!("Attempting cookie-based authentication instead...");
                                    return self.cookie_auth_fallback(url, transport).await;
                                }

                                // A browser login starts from an https URL only.
                                #[cfg(feature = "browser")]
                                if is_https(url) {
                                    anyhow::bail!(
                                        "No login form found (JavaScript execution failed).\n\
                                         💡 Try browser-based login: nab login <url> --browser\n\
                                         💡 Or log in via your browser, then use: nab fetch <url> --cookies brave"
                                    );
                                }
                                anyhow::bail!(
                                    "No login form found (JavaScript execution failed).\n\
                                     💡 Log in via your browser, then use: nab fetch <url> --cookies brave"
                                );
                            }
                        }
                    }
                    Err(e) => {
                        warn!("Failed to create JavaScript engine: {}", e);

                        // Try cookie-based auth as fallback
                        if self.cookie_header.is_some() {
                            info!("Attempting cookie-based authentication instead...");
                            return self.cookie_auth_fallback(url, transport).await;
                        }

                        anyhow::bail!(
                            "No login form found and JavaScript engine initialization failed"
                        );
                    }
                }
            } else {
                if is_spa {
                    warn!("No login form found — this appears to be a SPA (React/Vue/Angular)");
                    warn!(
                        "SPA login forms are rendered client-side and not visible to HTTP requests"
                    );
                }

                // Try cookie-based auth as fallback
                if self.cookie_header.is_some() {
                    info!("Attempting cookie-based authentication instead...");
                    return self.cookie_auth_fallback(url, transport).await;
                }

                if is_spa {
                    // A browser login starts from an https URL only.
                    #[cfg(feature = "browser")]
                    if is_https(url) {
                        anyhow::bail!(
                            "No login form found (SPA detected).\n\
                             💡 Try browser-based login: nab login <url> --browser\n\
                             💡 Or log in via your browser, then use: nab fetch <url> --cookies brave"
                        );
                    }
                    anyhow::bail!(
                        "No login form found (SPA detected).\n\
                         💡 Log in via your browser, then use: nab fetch <url> --cookies brave"
                    );
                }

                anyhow::bail!("No login form found on page");
            }
        };

        // If CAPTCHA detected, warn and try cookie fallback or browser
        if let Some(ref captcha_type) = captcha {
            warn!("{} detected on login form", captcha_type);
            if self.cookie_header.is_some() {
                info!("Falling back to browser cookie authentication...");
                return self.cookie_auth_fallback(url, transport).await;
            }
            // A browser login starts from an https URL only.
            if cfg!(feature = "browser") && is_https(url) {
                warn!("💡 CAPTCHA detected. Try browser-based login: nab login <url> --browser");
            } else {
                warn!("💡 CAPTCHA may block login. Try: nab fetch <url> --cookies brave");
            }
        }

        info!(
            "Found login form: {} {}",
            form.method,
            bare_url(&form.action)
        );

        // Step 3: Get credentials
        if self.login.is_none() && self.one_password.is_none() {
            anyhow::bail!("1Password authentication required but not enabled");
        }
        let login = self.resolve_login(url)?.ok_or_else(no_saved_login)?;
        let credential = login.credential();

        info!("Found credential: {}", credential.title);

        // Step 4: Fill form with credentials; refused before anything is sent
        // when the form has no single field for the password.
        Self::fill_form_with_credential(&mut form, &passwords, credential)?;

        // Step 5: Resolve the action against the page that served the form, and submit
        let mut target = SecretTarget::for_form(url, &page_url, &form, transport)?;
        debug!("Submitting form to: {}", bare_url(&target.action_url));

        let form_data = form.encode_urlencoded();

        // Origin of the page that served the form, for CSRF protection
        let origin = extract_origin(&page_url)?;
        let headers = [("Referer", page_url.as_str()), ("Origin", origin.as_str())];
        let response = post_secret(&self.client, &mut target, &headers, &form_data).await?;
        // Every scheme the password POST and its redirects used.
        let transport = target.transport;

        let mut final_url = response.url().to_string();
        let status = response.status();
        let (mut body, mut reply) = read_page(response).await?;
        ensure_accepted(status, &body)?;

        // Step 6: An MFA challenge comes first; whatever the URL says, a page
        // with one is not a completed login.
        if Self::detect_mfa_required(&body) {
            info!("MFA required, attempting to get OTP...");
            (final_url, body, reply) = self
                .handle_mfa(url, &final_url, &body, &login, transport)
                .await?;
        }

        Ok((
            LoginResult {
                success: true,
                final_url,
                body,
                message: "Login successful".to_string(),
            },
            reply,
        ))
    }

    /// Fill the login form: the password goes into the form's one
    /// `type="password"` input (of several, the single one marked
    /// `autocomplete="current-password"`), the username into a field
    /// matched by name among the other visible fields.
    ///
    /// Username names may be exact (`email`) or nested/namespaced, like Rails
    /// (`user_session[email]`), Django (`auth-email`), or generic patterns
    /// (`login_email`).
    ///
    /// # Errors
    ///
    /// Fails, before anything is sent, when the credential has a password
    /// and the form has no single password input to take it.
    fn fill_form_with_credential(
        form: &mut Form,
        passwords: &[PasswordInput],
        credential: &Credential,
    ) -> Result<()> {
        // Common username field name patterns
        let username_patterns = [
            "username",
            "user",
            "email",
            "login",
            "log",
            "user_name",
            "user_email",
            "email_address",
        ];

        if let Some(ref password) = credential.password {
            let key = password_field(passwords)?.to_owned();
            debug!("Filling password field: {}", key);
            form.fields.insert(key, password.clone());
        }

        // The username goes into a visible field that does not take a password.
        if let Some(ref username) = credential.username {
            let candidates: std::collections::HashMap<String, String> = form
                .fields
                .iter()
                .filter(|(name, _)| {
                    !form.hidden_fields.contains_key(*name)
                        && !passwords.iter().any(|p| &p.name == *name)
                })
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect();
            if let Some(key) = Self::find_matching_field(&candidates, &username_patterns) {
                debug!("Filling username field: {}", key);
                form.fields.insert(key, username.clone());
            }
        }

        Ok(())
    }

    /// Find a form field matching any of the given patterns.
    /// Checks exact match first, then substring match for nested names
    /// like `user_session[email]` or `auth-password`.
    fn find_matching_field(
        fields: &std::collections::HashMap<String, String>,
        patterns: &[&str],
    ) -> Option<String> {
        // Pass 1: exact match (highest priority)
        for pattern in patterns {
            if fields.contains_key(*pattern) {
                return Some(pattern.to_string());
            }
        }
        // Pass 2: field name contains pattern (handles nested/namespaced names)
        for pattern in patterns {
            for key in fields.keys() {
                let key_lower = key.to_lowercase();
                if key_lower.contains(pattern) {
                    return Some(key.clone());
                }
            }
        }
        None
    }

    /// Detect if MFA is required: a non-login form with a visible OTP field.
    fn detect_mfa_required(html: &str) -> bool {
        Form::parse_all(html).is_ok_and(|forms| forms.iter().any(|f| otp_field(f).is_some()))
    }

    /// Put the supplied cookies in the client's cookie store for `url`'s
    /// site, so cookies the site sets during the login (a CSRF cookie) are
    /// sent along with them. A client that can reach no store was already
    /// refused by [`AcceleratedClient::ensure_can_submit_credentials`].
    fn join_supplied_cookies(&self, url: &str) {
        let Some(cookies) = self.cookie_header.as_deref() else {
            return;
        };
        if let Ok(parsed) = url::Url::parse(url) {
            self.client.add_cookies(cookies, &parsed);
        }
    }

    /// Handle the MFA challenge in `html`, served at `page_url`; returns the
    /// final URL and body of the MFA submission.
    async fn handle_mfa(
        &self,
        login_url: &str,
        page_url: &str,
        html: &str,
        login: &SavedLogin,
        transport: SecretTransport,
    ) -> Result<(String, String, LoginResponse)> {
        // The TOTP is generated only once the MFA form is checked, for the
        // same item whose password was just used; never from a second lookup.
        let otp = || match login.credential().has_totp.then(|| login.current_totp()) {
            Some(Some(totp)) => Ok(totp),
            _ => Self::get_otp_from_other_sources(login_url),
        };
        self.submit_mfa_page(login_url, page_url, html, transport, otp)
            .await
    }

    /// [`Self::submit_mfa_page`] without what the reply answered with.
    #[cfg(test)]
    async fn submit_mfa(
        &self,
        login_url: &str,
        page_url: &str,
        html: &str,
        transport: SecretTransport,
        otp: impl FnOnce() -> Result<String>,
    ) -> Result<(String, String)> {
        let (final_url, body, _) = self
            .submit_mfa_page(login_url, page_url, html, transport, otp)
            .await?;
        Ok((final_url, body))
    }

    /// Submit the OTP from `otp` into the MFA form in `html`, served at
    /// `page_url`; `otp` runs only after the form's target is checked. Returns
    /// the final URL and body of the reply, and what it answered with.
    async fn submit_mfa_page(
        &self,
        login_url: &str,
        page_url: &str,
        html: &str,
        transport: SecretTransport,
        otp: impl FnOnce() -> Result<String>,
    ) -> Result<(String, String, LoginResponse)> {
        let forms = Form::parse_all(html)?;
        let (mfa_form, key) = forms
            .iter()
            .find_map(|f| otp_field(f).map(|k| (f, k.clone())))
            .context("No MFA form found")?;
        let mut target = SecretTarget::for_form(login_url, page_url, mfa_form, transport)?;

        let mut filled = mfa_form.clone();
        debug!("Filling MFA field: {}", key);
        filled.fields.insert(key, otp()?);

        let form_data = filled.encode_urlencoded();
        debug!("Submitting MFA form to: {}", bare_url(&target.action_url));
        let response = post_secret(&self.client, &mut target, &[], &form_data).await?;

        let final_url = response.url().to_string();
        let status = response.status();
        let (body, reply) = read_page(response).await?;
        check_mfa_reply(status, &body)?;
        Ok((final_url, body, reply))
    }

    /// Get OTP from SMS or email, never 1Password: the 1Password TOTP must come
    /// from the item whose password was used, which the caller already tried.
    fn get_otp_from_other_sources(login_url: &str) -> Result<String> {
        let host = host_of(login_url).context("No host in login URL")?;
        if let Some(otp_code) = OtpRetriever::get_message_otp(&host.to_string())? {
            info!("Got OTP from {}", otp_code.source);
            return Ok(otp_code.code);
        }
        anyhow::bail!("No OTP code available")
    }

    /// Detect CAPTCHA presence in HTML
    fn detect_captcha(html: &str) -> Option<String> {
        let html_lower = html.to_lowercase();
        if html_lower.contains("g-recaptcha") || html_lower.contains("grecaptcha") {
            Some("reCAPTCHA".to_string())
        } else if html_lower.contains("h-captcha") || html_lower.contains("hcaptcha") {
            Some("hCaptcha".to_string())
        } else if html_lower.contains("cf-turnstile") {
            Some("Cloudflare Turnstile".to_string())
        } else if html_lower.contains("captcha") && html_lower.contains("<img") {
            Some("Image CAPTCHA".to_string())
        } else {
            None
        }
    }

    /// Detect if page is a SPA (no server-rendered form)
    fn detect_spa(html: &str) -> bool {
        let html_lower = html.to_lowercase();
        let has_spa_markers = html_lower.contains("id=\"root\"")
            || html_lower.contains("id=\"app\"")
            || html_lower.contains("id=\"__next\"")
            || html_lower.contains("id=\"__nuxt\"")
            || html_lower.contains("ng-app")
            || html_lower.contains("data-reactroot");
        let has_no_form = !html_lower.contains("<form");
        has_spa_markers && has_no_form
    }

    /// Check if HTML contains inline scripts (not external src=)
    fn has_inline_scripts(html: &str) -> bool {
        // Look for <script> tags without src attribute
        // Simple heuristic: contains <script> but not all have src=
        let html_lower = html.to_lowercase();
        if !html_lower.contains("<script") {
            return false;
        }

        // Check if there are any script tags without src attribute
        // by looking for <script> followed by > (not src=)
        html_lower.contains("<script>") || html_lower.contains("<script ")
    }

    /// Fallback: use the supplied cookies to access the target URL directly,
    /// on the same checked transport as the login page (see
    /// [`Self::replay_session`], the one place a replay is judged). The
    /// supplied cookies are already in the client's store
    /// ([`Self::join_supplied_cookies`] ran when the flow started), together
    /// with whatever the site rotated since: they are not seeded again.
    ///
    /// Refused before any request when the login page fetch already used HTTPS
    /// (`transport`) and `url` is plain HTTP: the replay would send the client's
    /// cookies, the rotated ones included, over plain HTTP after HTTPS.
    async fn cookie_auth_fallback(
        &self,
        url: &str,
        transport: SecretTransport,
    ) -> Result<(LoginResult, LoginResponse)> {
        let cookies = self
            .cookie_header
            .as_deref()
            .context("No browser cookies available for fallback")?;
        ensure_cookie_pair(cookies)?;
        if transport == SecretTransport::HttpsOnly && !is_https(url) {
            anyhow::bail!(
                "Refusing to replay the session cookies over plain HTTP: the login already used \
                 HTTPS, so the cookies are never sent over HTTP after it. Use the https URL"
            );
        }
        self.replay_session(url).await
    }

    /// Put the browser's `cookies` (a `Cookie:` header value) in the client's
    /// store for `url`, then replay them ([`Self::replay_session`]). Seeded
    /// here, once, because this is where the browser's cookies enter the
    /// flow. Fails, before anything is sent, when the header holds no
    /// `name=value` pair: nothing would be replayed, and a public page must not
    /// pass for a login.
    #[cfg(any(feature = "browser", test))]
    async fn replay_cookies_page(
        &self,
        url: &str,
        cookies: &str,
    ) -> Result<(LoginResult, LoginResponse)> {
        ensure_cookie_pair(cookies)?;
        self.client.ensure_can_submit_credentials()?;
        let start = url::Url::parse(url).context("Invalid login URL")?;
        self.client.add_cookies(cookies, &start);
        self.replay_session(url).await
    }

    /// [`Self::replay_cookies_page`] without what the page answered with.
    #[cfg(test)]
    async fn replay_cookies(&self, url: &str, cookies: &str) -> Result<LoginResult> {
        Ok(self.replay_cookies_page(url, cookies).await?.0)
    }

    /// Fetch `url` with the session cookies already in the client's store and
    /// judge the page: the one replay of a session, for the cookie fallback
    /// and the browser login alike.
    ///
    /// The page is fetched on the checked transport of the login: every hop is
    /// approved under the client's own SSRF policy, and pinned to the approved
    /// address unless a proxy carries the request (then the proxy resolves the
    /// name and enforces the destination). A client nab did not build is
    /// refused before anything is sent. A redirect that leaves the origin of
    /// `url` is not followed: the cookie rules look at hosts and paths, never
    /// ports, so following it could send the session to another service. The
    /// result is `success: false`, naming the status, when the page is not a
    /// 2xx, cannot be read or is too large to check, the chain left the origin
    /// (nothing was verified), or the page still shows a login form, CAPTCHA,
    /// MFA challenge or a login path.
    async fn replay_session(&self, url: &str) -> Result<(LoginResult, LoginResponse)> {
        self.client.ensure_can_submit_credentials()?;
        // A hop with no session cookie to send (none was supplied, or the site
        // removed it) is not sent: no request goes out without the session,
        // and a public page can never pass for a login.
        let fetched = match fetch_checked(&self.client, url, RedirectScope::SameOriginOnly).await {
            Ok(fetched) => fetched,
            Err(error) if error.downcast_ref::<NoSessionCookie>().is_some() => {
                return Ok((
                    LoginResult {
                        success: false,
                        final_url: url.to_owned(),
                        body: String::new(),
                        message:
                            "Login rejected: no session cookie is left to replay for this page"
                                .to_owned(),
                    },
                    LoginResponse::default(),
                ));
            }
            Err(error) => return Err(error),
        };
        let (response, left_origin) = (fetched.response, fetched.left_origin);
        let final_url = response.url().to_string();
        let status = response.status();
        let seen = LoginResponse::of(&response, 0);
        let rejected = |body: String, reason: &str| {
            let reply = LoginResponse {
                body_bytes: body.len(),
                ..seen.clone()
            };
            (
                LoginResult {
                    success: false,
                    final_url: final_url.clone(),
                    body,
                    message: format!("Login rejected: the site answered {status}{reason}"),
                },
                reply,
            )
        };
        // The status decides before the body is read: a stalled or huge error
        // body cannot change the answer.
        if !status.is_success() && left_origin.is_none() {
            return Ok(rejected(String::new(), ""));
        }
        // A chain that left the origin was not followed: the cookies did not go
        // there, so nothing was verified, whatever the page there says.
        if let Some(next) = left_origin {
            let reason = format!(
                ", and redirected to {}, so the session was not verified. {MANUAL_SIGN_IN}",
                origin_text(&next)
            );
            return Ok(rejected(String::new(), &reason));
        }
        let Ok((bytes, truncated)) =
            crate::http_client::read_body_capped(response, crate::ssrf::DEFAULT_MAX_BODY_SIZE)
                .await
        else {
            return Ok(rejected(
                String::new(),
                ", and the page could not be read to the end",
            ));
        };
        let body = String::from_utf8_lossy(&bytes).into_owned();
        let seen = LoginResponse {
            body_bytes: bytes.len(),
            ..seen.clone()
        };
        if truncated {
            return Ok(rejected(
                body,
                ", and the page was too large to check for a login form",
            ));
        }

        // The same checks as a form login: a 2xx page that shows no login
        // form, CAPTCHA or MFA challenge, at a URL that is not a login page.
        let reason = if ensure_accepted(status, &body).is_err() {
            Some(", and showed the login form again")
        } else if Self::detect_captcha(&body).is_some() {
            Some(", and showed a CAPTCHA")
        } else if Self::detect_mfa_required(&body) {
            Some(", and asked for a second factor")
        } else if is_login_path(&final_url) {
            Some(", and the page it ended on is a login page")
        } else {
            None
        };
        if let Some(reason) = reason {
            return Ok(rejected(body, reason));
        }
        Ok((
            LoginResult {
                success: true,
                final_url,
                body,
                message: "Authenticated via browser cookies".to_string(),
            },
            seen,
        ))
    }

    /// Deprecated no-op: saves nothing, to disk or anywhere else.
    ///
    /// Cookies stay in memory for the client's lifetime. The
    /// `nab login --save-session` option that called this is gone.
    #[deprecated(
        note = "stores nothing (cookies stay in memory for the client's lifetime); removal is proposed for the next breaking release"
    )]
    pub fn save_session(&self, _url: &str, _save: bool) -> Result<()> {
        // Session cookie saving will use the cookie jar from AcceleratedClient
        // The reqwest client already handles cookies automatically
        // For now, we can skip explicit session saving since cookies are
        // maintained in memory during the client lifetime

        // Future: implement persistent session storage in ~/.nab/sessions/
        warn!("Session saving not yet implemented (cookies maintained in memory)");
        Ok(())
    }

    /// Browser-based login flow (requires browser feature)
    #[cfg(feature = "browser")]
    async fn browser_login(&self, url: &str) -> Result<(LoginResult, LoginResponse)> {
        use crate::browser::BrowserLogin;

        // Before the browser is touched: a login the replay cannot carry must
        // not cost the user a login in Chrome.
        ensure_https_for_replay(url)?;
        self.client.ensure_can_submit_credentials()?;
        info!("Starting browser-based login for {}", bare_url(url));

        // Connect to running Chrome instance
        let browser = BrowserLogin::connect(None).await
            .context("Failed to connect to Chrome. Start Chrome with: google-chrome --remote-debugging-port=9222")?;

        // Get credentials from 1Password if available
        let credential = self.resolve_login(url)?.map(|l| l.credential().clone());

        // Perform browser login
        let cookies = browser
            .login(url, credential.as_ref())
            .await
            .context("Browser login failed")?;

        info!("Browser login successful, got {} cookies", cookies.len());

        // Convert cookies to header format
        let cookie_header = BrowserLogin::cookies_to_header(&cookies);

        // Fetch the page with the authenticated session
        self.replay_cookies_page(url, &cookie_header).await
    }
}

/// Result of a login attempt
#[derive(Debug, Clone)]
pub struct LoginResult {
    pub success: bool,
    pub final_url: String,
    pub body: String,
    pub message: String,
}

/// What the page a login ended on answered with, which [`LoginResult`] does not
/// carry: the status, the `Content-Type` the server declared and the number of
/// bytes downloaded (after content decoding, before charset decoding). The
/// status and the type are `None` when no response stands behind the result
/// (a replay with no session cookie left to send).
#[doc(hidden)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoginResponse {
    pub status: Option<u16>,
    pub content_type: Option<String>,
    pub body_bytes: usize,
}

impl LoginResponse {
    /// The response's status and declared type, with `body_bytes` read.
    fn of(response: &reqwest::Response, body_bytes: usize) -> Self {
        Self {
            status: Some(response.status().as_u16()),
            content_type: response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
            body_bytes,
        }
    }
}

/// Read a login page up to the download cap and decode it by its declared
/// charset, as `read_text_capped` does, and report what it answered with.
async fn read_page(response: reqwest::Response) -> Result<(String, LoginResponse)> {
    let status_and_type = LoginResponse::of(&response, 0);
    let content_type = status_and_type.content_type.clone().unwrap_or_default();
    let bytes = crate::http_client::read_bytes_capped(response).await?;
    let text = crate::content::charset::decode_body(&bytes, &content_type).into_owned();
    Ok((
        text,
        LoginResponse {
            body_bytes: bytes.len(),
            ..status_and_type
        },
    ))
}

/// The input that takes the password: the form's only `type="password"`
/// input, or, of several, the single one marked
/// `autocomplete="current-password"` (a sign-up or change-password form has
/// a new and a confirm field). Anything else is ambiguous and refused.
fn password_field(passwords: &[PasswordInput]) -> Result<&str> {
    let is_current = |p: &&PasswordInput| {
        p.autocomplete.as_deref().is_some_and(|a| {
            a.split_ascii_whitespace()
                .any(|token| token.eq_ignore_ascii_case("current-password"))
        })
    };
    match passwords {
        [] => anyhow::bail!("Refusing to log in: the login form has no password field"),
        [only] => Ok(&only.name),
        several => {
            let mut current = several.iter().filter(is_current);
            match (current.next(), current.next()) {
                (Some(input), None) => Ok(&input.name),
                _ => anyhow::bail!(
                    "Refusing to log in: the login form has {} password fields and no single \
                     one is marked as the current password",
                    several.len()
                ),
            }
        }
    }
}

/// Hop limit for a login page fetch, and for the redirects of a password or
/// OTP submission.
const MAX_SECRET_REDIRECTS: usize = 10;

/// The visible field of a non-login form that asks for an OTP, if any: the
/// one rule for both noticing an MFA challenge and filling it. Hidden fields
/// and CSRF names never get the code; a bare `code` field counts, a
/// `referral_code` or `postcode` does not. Short words count only as whole
/// `_`/`-` separated parts, so `hotcakes` is not an OTP field. A code field
/// wins over an OTP device or challenge field.
fn otp_field(form: &Form) -> Option<&String> {
    if form.is_login_form {
        return None;
    }
    let is_otp_name = |name: &str| {
        let name = name.to_lowercase().replace('-', "_");
        let otp_parts = ["otp", "totp", "otc", "2fa"];
        let otp_words = [
            "passcode",
            "confirmation_code",
            "two_factor",
            "mfa_code",
            "sms_code",
            "auth_code",
            "authentication_code",
            "one_time",
            "verification_code",
            "security_code",
        ];
        !name.contains("csrf")
            && (name == "code"
                || name.split('_').any(|part| otp_parts.contains(&part))
                || otp_words.iter().any(|w| name.contains(w)))
    };
    let is_aside = |name: &str| {
        let name = name.to_lowercase();
        name.contains("device") || name.contains("challenge")
    };
    // Sorted, so a form with two candidates always gets the same one.
    form.fields
        .keys()
        .filter(|k| !form.hidden_fields.contains_key(*k) && is_otp_name(k))
        .min_by_key(|k| (is_aside(k), *k))
}

/// Fails unless the reply to a password or OTP submission is a 2xx page that
/// does not show the login form again: an error, a final redirect or the
/// login form shown again is not a login.
fn ensure_accepted(status: reqwest::StatusCode, body: &str) -> Result<()> {
    if !status.is_success() {
        anyhow::bail!("Login rejected: the site answered {status}");
    }
    if matches!(Form::find_login_form(body), Ok(Some(f)) if f.is_login_form) {
        anyhow::bail!("Login rejected: the site showed the login form again");
    }
    Ok(())
}

/// Fails unless the reply to an OTP submission shows it was accepted: an
/// error status, or the OTP challenge shown again, is not a login.
fn check_mfa_reply(status: reqwest::StatusCode, body: &str) -> Result<()> {
    ensure_accepted(status, body)?;
    if LoginFlow::detect_mfa_required(body) {
        anyhow::bail!("Login rejected: the site asked for the OTP again");
    }
    Ok(())
}

/// Which schemes a password or OTP may still travel over. It only tightens:
/// once any page, redirect hop or submission of a login flow is HTTPS, every
/// later secret submission must be HTTPS too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SecretTransport {
    AnyScheme,
    HttpsOnly,
}

impl SecretTransport {
    #[cfg(test)]
    fn of(url: &str) -> Self {
        Self::AnyScheme.after(url)
    }

    fn after(self, url: &str) -> Self {
        if self == Self::HttpsOnly || is_https(url) {
            Self::HttpsOnly
        } else {
            Self::AnyScheme
        }
    }
}

/// The login flow found a form that needs a credential and 1Password has none
/// saved for exactly this host.
#[derive(Debug)]
pub(crate) struct NoSavedLogin;

impl std::fmt::Display for NoSavedLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("No credentials found in 1Password for this URL")
    }
}

impl std::error::Error for NoSavedLogin {}

fn no_saved_login() -> anyhow::Error {
    anyhow::Error::new(NoSavedLogin)
}

/// Whether `error` (or a cause) is the login flow's "no saved login for this host".
#[must_use]
pub fn login_needs_saved_login(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(<dyn std::error::Error>::is::<NoSavedLogin>)
}

/// Fails unless the `Cookie:` header value holds at least one `name=value`
/// pair: with none, nothing would be replayed.
fn ensure_cookie_pair(cookies: &str) -> Result<()> {
    let has_pair = cookies
        .split(';')
        .filter_map(|pair| pair.split_once('='))
        .any(|(name, _)| !name.trim().is_empty());
    if has_pair {
        return Ok(());
    }
    anyhow::bail!("No usable cookie to replay: the cookie header holds no name=value pair")
}

/// Whether a path segment of `url` is a login page: `login` or `signin`, or a
/// name that starts with one (`login.php`). The host and the query do not
/// count: `login.example` is a site, and `?next=/login` a parameter.
fn is_login_path(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    parsed.path_segments().is_some_and(|mut segments| {
        segments.any(|segment| {
            let segment = segment.to_ascii_lowercase();
            segment.starts_with("login") || segment.starts_with("signin")
        })
    })
}

fn is_https(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| u.scheme() == "https")
}

/// The browser's session cookies are replayed only to an https login URL:
/// refused before the browser is touched.
#[cfg(any(feature = "browser", test))]
fn ensure_https_for_replay(url: &str) -> Result<()> {
    if is_https(url) {
        return Ok(());
    }
    anyhow::bail!(
        "Refusing to use the browser's session cookies: the login URL must be https, \
         so the cookies are never sent over plain HTTP"
    )
}

/// Where a secret-bearing form goes: the page the login started on, the
/// form action, the body's content type and the schemes still allowed.
struct SecretTarget<'a> {
    login_url: &'a str,
    action_url: String,
    content_type: &'a str,
    transport: SecretTransport,
}

impl<'a> SecretTarget<'a> {
    /// Where `form`, served at `page_url` in a login that started at
    /// `login_url`, may be submitted. The page and the action, resolved
    /// against the page (not the login URL), must both be on the login host
    /// and, once the flow has used HTTPS, HTTPS too.
    fn for_form(
        login_url: &'a str,
        page_url: &str,
        form: &'a Form,
        transport: SecretTransport,
    ) -> Result<Self> {
        // The form's page is on the login origin too, not just its action.
        ensure_authorized(login_url, page_url, transport)?;
        let transport = transport.after(page_url);
        let action_url = form.resolve_action(page_url)?;
        ensure_authorized(login_url, &action_url, transport)?;
        Ok(Self {
            login_url,
            action_url,
            content_type: form.content_type(),
            transport,
        })
    }
}

/// Test support: submit an already filled form, served at `page_url` in a
/// login that started at `login_url`, through the checked transport, so the
/// tests can drive the transport rules without a login page.
#[cfg(test)]
async fn submit_secret_form(
    client: &AcceleratedClient,
    login_url: &str,
    page_url: &str,
    form: &Form,
) -> Result<reqwest::Response> {
    client.ensure_can_submit_credentials()?;
    let mut target =
        SecretTarget::for_form(login_url, page_url, form, SecretTransport::of(login_url))?;
    post_secret(client, &mut target, &[], &form.encode_urlencoded()).await
}

/// Log in at `url` with a username and password the user typed in, on the
/// same checked flow as a saved login ([`LoginFlow`]): the login page is
/// fetched on the checked transport (for a named session every hop is
/// approved and pinned), `cookies`, a `Cookie:` header value, join the
/// client's cookie store first, the login form is chosen and its own fields
/// filled, the password goes only to the login host and stays on HTTPS once
/// any hop used it, and the reply is checked. An MFA step takes its OTP from
/// SMS or email, never from 1Password.
///
/// # Errors
///
/// Fails when the client cannot carry credentials, the page has no login
/// form, a hop or the submission is refused, or the site rejects the login.
pub async fn login_with_password(
    client: AcceleratedClient,
    url: &str,
    username: &str,
    password: &str,
    cookies: Option<String>,
) -> Result<LoginResult> {
    let host = host_of(url).context("No host in login URL")?;
    let credential = Credential {
        title: "Entered login".to_owned(),
        username: Some(username.to_owned()),
        password: Some(password.to_owned()),
        url: None,
        totp: None,
        has_totp: false,
        passkey_credential_id: None,
    };
    // No 1Password item: `has_totp` is false, so no TOTP is ever generated.
    let login = SavedLogin::new(credential, HostCheck::Exact, host, String::new());
    LoginFlow::new(client, false, cookies)
        .with_login(login)
        .login(url)
        .await
}

mod secret_post;
use secret_post::{NoSessionCookie, RedirectScope, fetch_checked, post_secret};

/// The login a lookup with no user confirmation may use: the first one saved
/// for exactly the visited host. A parent-domain login reaches the flow only
/// through [`LoginFlow::with_login`], after the caller asked the user.
fn pick_login(logins: Vec<SavedLogin>) -> Option<SavedLogin> {
    crate::auth::first_exact_login(logins)
}

/// Refuse to send a password, an OTP or the login's cookies anywhere but the
/// origin the login started on: the credential was approved for it, and
/// another host, another port, another scheme or a downgrade hands it out.
/// The one rule of the login transport, applied to a form's page and action
/// (`SecretTarget::for_form`) and to every hop of a credential POST. In order:
/// the host must be the login host; once the flow has used HTTPS, plain HTTP
/// is refused; and the origin must be the login origin, or the same host
/// upgraded from plain HTTP on port 80 to HTTPS on port 443 (one direction
/// only). Every refusal opens with the sentence it always had and names both
/// the login origin and the refused one.
pub(crate) fn ensure_authorized(
    login_url: &str,
    hop_url: &str,
    transport: SecretTransport,
) -> Result<()> {
    let login_host = host_of(login_url).context("No host in login URL")?;
    let hop_host = host_of(hop_url).context("No host in form action")?;
    let (Ok(login), Ok(hop)) = (url::Url::parse(login_url), url::Url::parse(hop_url)) else {
        anyhow::bail!("Invalid login URL or form action");
    };
    // Formatted only when a refusal needs them: the allowed hop pays nothing.
    let origins = || (origin_text(&login), origin_text(&hop));
    if login_host != hop_host {
        let (login_origin, hop_origin) = origins();
        anyhow::bail!(
            "Refusing to submit credentials to {hop_host}: the login started on {login_host} \
             (the login origin is {login_origin}, this hop is {hop_origin})"
        );
    }
    if transport.after(login_url) == SecretTransport::HttpsOnly && !is_https(hop_url) {
        let (login_origin, hop_origin) = origins();
        anyhow::bail!(
            "Refusing to submit credentials over plain HTTP to {hop_host}: the login already used \
             HTTPS (the login origin is {login_origin}, this hop is {hop_origin})"
        );
    }
    if secret_post::body_may_follow(&login, &hop) {
        return Ok(());
    }
    let (login_origin, hop_origin) = origins();
    anyhow::bail!(
        "Refusing to submit credentials to {hop_origin}: the login started on {login_origin}"
    )
}

/// An origin as the refusals name it: host, effective port and scheme.
fn origin_text(url: &url::Url) -> String {
    format!(
        "{} port {} ({})",
        url.host_str().unwrap_or("?"),
        url.port_or_known_default().unwrap_or(0),
        url.scheme()
    )
}

/// The way forward when a login without `--browser` is stopped at a redirect
/// off its origin: fixed prose, no URL, no path and no pasted command (what a
/// site puts in a URL can hold a token, and a command built from input can be
/// shell code). A browser login (`--browser`) is confined to the login origin
/// too, so it is not a route for a sign-on that passes through another site;
/// signing in in the user's own browser and fetching the page they want is.
const MANUAL_SIGN_IN: &str = "For a sign-on that passes through another site: sign in in \
    your own browser, then fetch the https page you want directly with that browser's cookies \
    (nab fetch --cookies <browser>).";

/// What a refused redirect of a page or a submission tells the user: the one
/// rule and its one exception, then the way forward.
fn redirect_hint() -> String {
    format!(
        "A login stays on the site it started on (plain http on port 80 may move to https on \
         port 443 of the same host). {MANUAL_SIGN_IN}"
    )
}

/// A refusal of a redirect of the login (`what` says whose: the login page's or
/// a submission's), with the way forward appended. The refusal names origins
/// only (scheme, host, port), never a path or query.
fn redirect_refusal(what: &str, refusal: &anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!("Refusing to follow {what}: {refusal}. {}", redirect_hint())
}

/// `url` as scheme, host and path: the query, fragment and user info a site
/// puts in a form action or a redirect can hold a session token, and a log
/// line must not carry it.
fn bare_url(url: &str) -> String {
    if let Ok(mut parsed) = url::Url::parse(url) {
        parsed.set_query(None);
        parsed.set_fragment(None);
        parsed.set_username("").ok();
        parsed.set_password(None).ok();
        return parsed.into();
    }
    // Not absolute (a relative or `//host` action): keep the path, and for
    // `//host` drop what stands before an `@`.
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let Some(after_slashes) = path.strip_prefix("//") else {
        return path.to_owned();
    };
    let slash = after_slashes.find('/').unwrap_or(after_slashes.len());
    let (authority, rest) = after_slashes.split_at(slash);
    let host = authority.rsplit('@').next().unwrap_or_default();
    format!("//{host}{rest}")
}

/// Extract origin (scheme + host) from URL for CSRF protection
fn extract_origin(url: &str) -> Result<String> {
    let parsed = url::Url::parse(url).context("Invalid URL")?;
    let scheme = parsed.scheme();
    let host = parsed.host_str().context("No host in URL")?;
    let port = parsed.port();

    if let Some(p) = port {
        Ok(format!("{scheme}://{host}:{p}"))
    } else {
        Ok(format!("{scheme}://{host}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::HostCheck;

    #[test]
    fn test_detect_mfa_required() {
        let html_with_mfa = r#"
            <html>
                <body>
                    <form>
                        <input name="verification_code">
                    </form>
                </body>
            </html>
        "#;

        assert!(LoginFlow::detect_mfa_required(html_with_mfa));

        let html_without_mfa = r"
            <html>
                <body>
                    <p>Welcome back!</p>
                </body>
            </html>
        ";

        assert!(!LoginFlow::detect_mfa_required(html_without_mfa));
    }

    /// MIK-11437 S4.1a: a logged URL has no user info, query or fragment, also
    /// when it is a relative or `//host` form action.
    #[test]
    fn a_logged_url_has_no_secret_parts() {
        assert_eq!(
            bare_url("https://u:p@h.example/a?t=1#f"),
            "https://h.example/a"
        );
        assert_eq!(bare_url("/session?token=x"), "/session");
        assert_eq!(bare_url("//u:p@h.example/s?token=x"), "//h.example/s");
    }

    #[test]
    fn test_fill_form_with_credential() {
        use std::collections::HashMap;

        let mut form = Form {
            action: "/login".to_string(),
            method: "POST".to_string(),
            enctype: "application/x-www-form-urlencoded".to_string(),
            fields: HashMap::from([
                ("username".to_string(), String::new()),
                ("password".to_string(), String::new()),
            ]),
            hidden_fields: HashMap::new(),
            is_login_form: true,
        };

        let credential = Credential {
            title: "Test Site".to_string(),
            username: Some("testuser".to_string()),
            password: Some("testpass".to_string()),
            url: None,
            totp: None,
            has_totp: false,
            passkey_credential_id: None,
        };

        let passwords = [PasswordInput {
            name: "password".to_owned(),
            autocomplete: None,
        }];
        LoginFlow::fill_form_with_credential(&mut form, &passwords, &credential).unwrap();

        assert_eq!(form.fields.get("username"), Some(&"testuser".to_string()));
        assert_eq!(form.fields.get("password"), Some(&"testpass".to_string()));

        // A preset login is used as is, with no second lookup, and only for
        // the host it was matched for.
        let host = host_of("https://example.com").unwrap();
        let login = SavedLogin::new(credential, HostCheck::Exact, host, "item-1".to_owned());
        let client = AcceleratedClient::new().unwrap();
        let flow = LoginFlow::new(client, false, None).with_login(login);
        let used = flow.resolve_login("https://example.com/login").unwrap();
        let title = used.map(|l| l.credential().title.clone());
        assert_eq!(title, Some("Test Site".to_string()));
        assert!(flow.resolve_login("https://other.example").is_err());
    }

    #[test]
    fn lookup_without_confirmation_never_picks_a_parent_domain_login() {
        let login = |title: &str, check: HostCheck| {
            let credential = Credential {
                title: title.to_owned(),
                username: None,
                password: Some("secret".to_owned()),
                url: None,
                totp: None,
                has_totp: false,
                passkey_credential_id: None,
            };
            let host = host_of("https://gist.github.com").unwrap();
            SavedLogin::new(credential, check, host, title.to_owned())
        };
        let parent = || HostCheck::Confirm {
            saved_host: "github.com".to_owned(),
            visited_host: "gist.github.com".to_owned(),
        };
        // Parent-only: nothing is used.
        assert!(pick_login(vec![login("parent", parent())]).is_none());
        // An exact row is used even when a parent row ranks ahead of it.
        let chosen = pick_login(vec![
            login("parent", parent()),
            login("exact", HostCheck::Exact),
        ])
        .expect("exact login");
        assert_eq!(chosen.credential().title, "exact");
    }

    #[test]
    fn credentials_are_only_submitted_to_the_login_host() {
        let login = "https://github.com/login";
        let check = |action| ensure_authorized(login, action, SecretTransport::of(login));
        assert!(check("https://github.com/session").is_ok());
        assert!(check("https://evil.example/collect").is_err());
        assert!(check("https://api.github.com/session").is_err());
        assert!(check("http://github.com/session").is_err());
    }

    #[test]
    fn the_flows_own_missing_login_error_is_recognised_through_context() {
        // MIK-11345: the CLI asks about a parent-domain login only for this error.
        let missing = no_saved_login();
        assert!(login_needs_saved_login(&missing));
        assert!(login_needs_saved_login(&missing.context("login failed")));
        assert_eq!(
            no_saved_login().to_string(),
            "No credentials found in 1Password for this URL"
        );
        for other in [
            "Failed to fetch the login page",
            "1Password authentication required but not enabled",
            "No credentials found in 1Password for this URL, said a page",
        ] {
            assert!(!login_needs_saved_login(&anyhow::anyhow!(other)), "{other}");
        }
        // An unrelated error whose text is exactly the missing-login message
        // is not the flow's own error.
        let lookalike = anyhow::anyhow!("No credentials found in 1Password for this URL");
        assert!(!login_needs_saved_login(&lookalike));
        assert!(!login_needs_saved_login(&lookalike.context("login failed")));
    }

    #[test]
    fn https_reached_anywhere_in_the_flow_forbids_later_http() {
        let login = "http://github.com/login";
        let plain = SecretTransport::of(login);
        assert!(ensure_authorized(login, "http://github.com/session", plain).is_ok());
        // The page answered from HTTPS, or a hop or the password POST was HTTPS.
        let secured = plain.after("https://github.com/login");
        assert_eq!(secured, SecretTransport::HttpsOnly);
        let later = secured.after("http://github.com/mfa");
        assert_eq!(later, SecretTransport::HttpsOnly);
        assert!(ensure_authorized(login, "http://github.com/mfa", secured).is_err());
        assert!(ensure_authorized(login, "https://github.com/mfa", secured).is_ok());
    }

    #[test]
    fn a_form_served_from_another_port_is_refused_even_when_its_action_points_back() {
        // MIK-11224 round 2: the page that supplies the credential form must be on
        // the login origin too, not only the action.
        use std::collections::HashMap;
        let form = Form {
            action: "https://github.com/session".to_string(),
            method: "POST".to_string(),
            enctype: "application/x-www-form-urlencoded".to_string(),
            fields: HashMap::new(),
            hidden_fields: HashMap::new(),
            is_login_form: true,
        };
        let https = SecretTransport::HttpsOnly;
        let login = "https://github.com/login";
        assert!(SecretTarget::for_form(login, "https://github.com/login", &form, https).is_ok());
        assert!(
            SecretTarget::for_form(login, "https://github.com:8443/login", &form, https).is_err()
        );
    }

    #[test]
    fn a_form_action_on_another_origin_is_refused_naming_both_ports() {
        // MIK-11224: the same scheme means the same port; plain http to https
        // is the default 80 to 443 pair only.
        let ok = |login, action| ensure_authorized(login, action, SecretTransport::of(login));
        assert!(ok("https://github.com/login", "https://github.com/s").is_ok());
        assert!(ok("http://github.com/login", "https://github.com/s").is_ok());
        assert!(ok("http://github.com/login", "http://github.com/s").is_ok());
        let wrong = [
            ("https://github.com/login", "https://github.com:8443/s"),
            ("http://github.com/login", "https://github.com:8443/s"),
            ("http://github.com/login", "http://github.com:8080/s"),
            ("https://github.com/login", "http://github.com/s"),
        ];
        for (login, action) in wrong {
            let error = ok(login, action).unwrap_err().to_string();
            assert!(error.contains("port"), "{login} to {action}: {error}");
        }
        let error = ok("https://github.com/login", "https://github.com:8443/s")
            .unwrap_err()
            .to_string();
        assert!(error.contains("8443") && error.contains("443"), "{error}");
    }

    /// MIK-11427: the one rule, as a table. `reached` says the flow already
    /// used HTTPS; each hop is compared with the login URL, not the previous
    /// hop, so http, https, http and https, http, https both refuse the plain
    /// leg.
    #[test]
    fn the_login_rule_is_one_table_for_every_spelling_of_an_origin() {
        let login_http = "http://example.com/login";
        let login_https = "https://example.com/login";
        let plain = SecretTransport::of(login_http);
        let secured = plain.after("https://example.com/login");
        let cases = [
            // (login, hop, flow already used HTTPS, allowed)
            (login_http, "http://example.com/next", false, true),
            (login_https, "https://example.com/next", true, true),
            // the one-way default-port upgrade
            (login_http, "https://example.com/next", false, true),
            (login_http, "https://example.com:443/next", false, true),
            // the downgrade, in either order
            (login_https, "http://example.com/next", true, false),
            (login_http, "http://example.com/next", true, false),
            // not the default pair
            (login_http, "http://example.com:8080/next", false, false),
            (login_http, "https://example.com:8443/next", false, false),
            (login_https, "https://example.com:8443/next", true, false),
            // spellings of the same origin
            (login_http, "http://EXAMPLE.com/next", false, true),
            (login_http, "http://user:pw@example.com/next", false, true),
            (login_http, "http://example.com:80/next", false, true),
            // spellings of another origin
            (login_http, "http://example.com./next", false, false),
            (login_http, "http://93.184.216.34/next", false, false),
            (login_http, "http://www.example.com/next", false, false),
        ];
        for (login, hop, reached, allowed) in cases {
            let transport = if reached { secured } else { plain };
            let result = ensure_authorized(login, hop, transport);
            assert_eq!(
                result.is_ok(),
                allowed,
                "{login} to {hop} (https reached: {reached}): {result:?}"
            );
            if let Err(error) = result {
                assert!(
                    error
                        .to_string()
                        .starts_with("Refusing to submit credentials"),
                    "{error}"
                );
            }
        }
        // Every refusal names both origins, the host case included.
        let error = ensure_authorized(login_http, "https://www.example.com/next", plain)
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("Refusing to submit credentials to www.example.com:")
                && error.contains("example.com port 80 (http)")
                && error.contains("www.example.com port 443 (https)"),
            "{error}"
        );
        let error = ensure_authorized(login_https, "http://example.com/next", secured)
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("Refusing to submit credentials over plain HTTP to example.com")
                && error.contains("example.com port 443 (https)")
                && error.contains("example.com port 80 (http)"),
            "{error}"
        );
        // Compared with the login URL, not the previous hop: after HTTPS the
        // login's plain-http leg stays refused.
        assert!(ensure_authorized(login_http, "https://example.com/hop", plain).is_ok());
        assert!(ensure_authorized(login_http, "http://example.com/back", secured).is_err());
    }

    /// MIK-11427: a refusal names origins, never what rides on a URL: not the
    /// user info, the path, the query or the fragment of either URL (they can
    /// hold a password, a session id or a one-time token).
    #[test]
    fn a_refusal_carries_no_user_info_path_query_or_fragment() {
        let login = "https://SECRETU1@example.com/SECRETPATH1?q=SECRETQ1#SECRETF1";
        let transport = SecretTransport::of(login);
        for hop in [
            // another host
            "https://SECRETU2@other.example/SECRETPATH2?q=SECRETQ2#SECRETF2",
            // plain http after HTTPS
            "http://SECRETU3@example.com/SECRETPATH3?q=SECRETQ3#SECRETF3",
            // another port
            "https://SECRETU4@example.com:8443/SECRETPATH4?q=SECRETQ4#SECRETF4",
        ] {
            let error = ensure_authorized(login, hop, transport)
                .expect_err("each of these hops is refused")
                .to_string();
            assert!(
                error.starts_with("Refusing to submit credentials"),
                "{hop}: {error}"
            );
            assert!(
                !error.contains("SECRET"),
                "{hop}: the refusal leaks: {error}"
            );
        }
    }

    fn mfa_form(fields: &[(&str, &str)]) -> Form {
        use std::collections::HashMap;
        let hidden = |t: &&(&str, &str)| t.1 == "hidden";
        Form {
            action: "mfa".to_string(),
            method: "POST".to_string(),
            enctype: "application/x-www-form-urlencoded".to_string(),
            fields: fields
                .iter()
                .map(|(n, _)| ((*n).to_string(), String::new()))
                .collect(),
            hidden_fields: fields
                .iter()
                .filter(hidden)
                .map(|(n, _)| ((*n).to_string(), "x".to_string()))
                .collect::<HashMap<_, _>>(),
            is_login_form: false,
        }
    }

    #[test]
    fn the_otp_goes_into_the_visible_otp_field_never_a_hidden_token() {
        let form = mfa_form(&[("csrf_token", "hidden"), ("2fa", "text")]);
        assert!(LoginFlow::detect_mfa_required(
            r#"<form><input type="hidden" name="csrf_token"><input name="2fa"></form>"#
        ));
        assert_eq!(otp_field(&form).map(String::as_str), Some("2fa"));
        // A hidden field is never the OTP field, whatever its name.
        let form = mfa_form(&[("otp", "hidden"), ("authenticity_token", "hidden")]);
        assert_eq!(otp_field(&form), None);
    }

    #[test]
    fn only_explicit_otp_names_or_an_exact_code_field_mean_mfa() {
        let page = |name: &str| format!(r#"<form><input name="{name}"></form>"#);
        for name in [
            "code",
            "otp",
            "otp_attempt",
            "totp",
            "2fa_code",
            "verification_code",
        ] {
            assert!(LoginFlow::detect_mfa_required(&page(name)), "{name}");
        }
        let not_otp = [
            "referral_code",
            "promo_code",
            "coupon_code",
            "zip_code",
            "postcode",
            "barcode",
            "country_code",
            "csrf_code",
            "q",
        ];
        for name in not_otp {
            assert!(!LoginFlow::detect_mfa_required(&page(name)), "{name}");
        }
    }

    #[test]
    fn a_rejected_otp_is_not_a_login() {
        use reqwest::StatusCode;
        let welcome = "<p>Welcome</p>";
        let again = r#"<form><input name="otp"></form>"#;
        assert!(check_mfa_reply(StatusCode::UNAUTHORIZED, welcome).is_err());
        assert!(check_mfa_reply(StatusCode::INTERNAL_SERVER_ERROR, welcome).is_err());
        assert!(check_mfa_reply(StatusCode::OK, again).is_err());
        assert!(check_mfa_reply(StatusCode::OK, welcome).is_ok());
    }

    #[test]
    fn round2_otp_names_are_explicit() {
        let form_with = |name: &str| format!(r#"<form><input name="{name}"></form>"#);
        let otp = [
            "sms_code",
            "auth_code",
            "authentication_code",
            "two_factor",
            "mfa_code",
            "otp_token",
            "passcode",
            "otc",
            "confirmation_code",
            "one-time-code",
            "sms-code",
        ];
        for name in otp {
            assert!(LoginFlow::detect_mfa_required(&form_with(name)), "{name}");
        }
        let not_otp = [
            "postcode",
            "barcode",
            "coupon_code",
            "referral_code",
            "mfa_enabled",
            "hotcakes",
            "scotch",
        ];
        for name in not_otp {
            assert!(!LoginFlow::detect_mfa_required(&form_with(name)), "{name}");
        }
    }

    #[test]
    fn round2_the_otp_goes_into_the_code_field_not_a_device_or_challenge() {
        let form = mfa_form(&[
            ("otp_device", "text"),
            ("otp_token", "text"),
            ("csrf_token", "hidden"),
        ]);
        assert_eq!(otp_field(&form).map(String::as_str), Some("otp_token"));
        let form = mfa_form(&[
            ("csrf_token", "text"),
            ("otp_challenge", "text"),
            ("otp_code", "text"),
        ]);
        assert_eq!(otp_field(&form).map(String::as_str), Some("otp_code"));
    }

    #[test]
    fn round2_only_a_2xx_reply_without_a_login_form_is_accepted() {
        use reqwest::StatusCode;
        let welcome = "<p>Welcome</p>";
        let search = r#"<form action="/search"><input name="q"></form>"#;
        assert!(check_mfa_reply(StatusCode::FOUND, welcome).is_err());
        assert!(check_mfa_reply(StatusCode::MULTIPLE_CHOICES, welcome).is_err());
        assert!(check_mfa_reply(StatusCode::OK, LOGIN_FORM).is_err());
        // A post-login page with a non-password form is still a login.
        assert!(check_mfa_reply(StatusCode::OK, search).is_ok());
        assert!(check_mfa_reply(StatusCode::OK, welcome).is_ok());
    }

    /// Logs in against a server whose password POST to /session gets `reply`;
    /// the login must fail with "Login rejected".
    async fn assert_login_rejected(reply: String) {
        let routes = vec![("/login", page(LOGIN_FORM)), ("/session", reply)];
        let (port, server) = serve(routes).await;
        let url = format!("http://127.0.0.1:{port}/login");

        let result = flow_for(&url).login(&url).await;

        let (seen, _) = server.await.unwrap();
        assert_eq!(seen, ["GET /login", "POST /session"]);
        let error = result.expect_err("this reply is not a completed login");
        assert!(error.to_string().contains("Login rejected"), "{error}");
    }

    #[tokio::test]
    async fn round2_a_reshown_login_form_is_not_a_login() {
        assert_login_rejected(page(LOGIN_FORM)).await;
    }

    #[tokio::test]
    async fn round2_a_final_3xx_reply_is_not_a_login() {
        let reply = "HTTP/1.1 300 Multiple Choices\r\nContent-Length: 0\r\n\
                     Connection: close\r\n\r\n";
        assert_login_rejected(reply.to_string()).await;
    }

    #[tokio::test]
    async fn a_post_hop_to_a_non_default_https_port_is_refused_and_is_not_counted_as_reached() {
        // MIK-11427: this test used to pin that a hop to `https://127.0.0.1:1`
        // (nothing listening) flips the sticky transport to HttpsOnly although
        // it fails to connect. That hop is not an authorized one (only http:80
        // to https:443 of the same host is), so it is refused before anything
        // goes there, and a refused hop was never reached: the transport stays
        // as it was. The flip on an authorized hop is pinned by
        // `https_reached_anywhere_in_the_flow_forbids_later_http`.
        let (listener, port) = Watched::bind().await;
        let server = Watched::start(
            listener,
            vec![(
                "/session",
                redirect("303 See Other", "https://127.0.0.1:1/session"),
            )],
        );
        let login = format!("http://127.0.0.1:{port}/session");
        let client = AcceleratedClient::new_http1_only().unwrap();
        let mut target = SecretTarget {
            login_url: &login,
            action_url: login.clone(),
            content_type: "application/x-www-form-urlencoded",
            transport: SecretTransport::of(&login),
        };
        let result = post_secret(&client, &mut target, &[], "password=hunter2").await;

        assert_eq!(server.finish().await.0, ["POST /session"]);
        let message = result.expect_err("the hop is refused").to_string();
        assert!(
            message.contains("Refusing to submit credentials")
                && message.contains("127.0.0.1 port 1 (https)")
                && message.contains(&format!("127.0.0.1 port {port} (http)")),
            "expected a refusal before anything is sent to https://127.0.0.1:1, naming both \
             origins (\"Refusing to submit credentials ... 127.0.0.1 port 1 (https) ... \
             127.0.0.1 port {port} (http)\"), got: {message}"
        );
        assert_eq!(
            target.transport,
            SecretTransport::AnyScheme,
            "a refused hop must not count as reached"
        );
    }

    #[tokio::test]
    async fn a_credential_post_that_cannot_connect_names_the_address_it_was_pinned_to() {
        // A named session pins each approved hop to an address, so a refused
        // connection can be blamed on it: the message says where nab went. The
        // URL is an IP literal, never a DNS answer, so it is not blamed on a
        // DNS filter. The connection must be direct: stand down under a proxy.
        if crate::http_client::environment_proxies_loopback() {
            return;
        }
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = closed.local_addr().unwrap();
        drop(closed);
        let login = format!("http://{addr}/session");
        let entry = crate::session::build_transient_entry(None, Some(&login)).unwrap();
        let client = AcceleratedClient::from_test_session(&entry, addr).unwrap();
        let mut target = SecretTarget {
            login_url: &login,
            action_url: login.clone(),
            content_type: "application/x-www-form-urlencoded",
            transport: SecretTransport::of(&login),
        };
        let error = post_secret(&client, &mut target, &[], "password=hunter2")
            .await
            .expect_err("nothing listens there");
        let text = format!("{error:#}");
        assert!(
            text.contains(&format!("connecting to {addr} failed")),
            "{text}"
        );
        assert!(!text.contains("DNS filter"), "{text}");
        // The password never appears in the message.
        assert!(!text.contains("hunter2"), "{text}");
    }

    /// The refusal a login hop to `url` meets on `client`.
    async fn login_hop_error(client: &AcceleratedClient, url: &str) -> anyhow::Error {
        let mut target = SecretTarget {
            login_url: url,
            action_url: url.to_owned(),
            content_type: "application/x-www-form-urlencoded",
            transport: SecretTransport::of(url),
        };
        post_secret(client, &mut target, &[], "password=hunter2")
            .await
            .expect_err("this hop cannot succeed")
    }

    #[tokio::test]
    async fn a_session_login_hop_is_refused_under_the_policy_the_session_is_given() {
        // The session's own route is the environment's; its login hops take
        // the policy handed in, as its ordinary requests do.
        let entry = crate::session::build_transient_entry(None, None).unwrap();
        let client = AcceleratedClient::from_session_with_policy(
            &entry,
            crate::ssrf::SsrfPolicy::deny_all(),
        )
        .unwrap();
        crate::ssrf::test_lookup::register(
            "private-s.mik11427.test",
            std::time::Duration::ZERO,
            vec!["10.0.0.9".parse().unwrap()],
        );
        for url in [
            "http://10.0.0.5/session",
            "http://private-s.mik11427.test/session",
        ] {
            let error = login_hop_error(&client, url).await;
            assert!(format!("{error:#}").contains("denied range"), "{url}");
        }
        // The same words `nab fetch` gives the same address.
        let literal = login_hop_error(&client, "http://10.0.0.5/session").await;
        assert!(
            format!("{literal:#}")
                .contains("SSRF blocked: IP address 10.0.0.5 is in a denied range"),
            "{literal:#}"
        );
    }

    #[tokio::test]
    async fn a_login_hop_is_judged_as_an_ordinary_request_on_the_same_client() {
        // MIK-11427 HOP.1: the same client, policy and lookup answers refuse
        // the same destination, on a request and on a login hop.
        let client = AcceleratedClient::new_guarded(
            crate::ssrf::SsrfPolicy::deny_all(),
            crate::http_client::Redirects::Follow,
            &crate::http_client::Route::Direct,
        )
        .unwrap();
        crate::ssrf::test_lookup::register(
            "private.mik11427.test",
            std::time::Duration::ZERO,
            vec!["10.0.0.9".parse().unwrap()],
        );
        for (url, denied) in [
            ("http://127.0.0.1:9/session", "127.0.0.1"),
            ("http://private.mik11427.test/session", "10.0.0.9"),
        ] {
            let ordinary = client
                .request_safe(url, crate::http_client::SafeRequestOptions::default())
                .await
                .expect_err("an ordinary request is refused");
            let login = login_hop_error(&client, url).await;
            for error in [&ordinary, &login] {
                let text = format!("{error:#}");
                assert!(
                    text.contains(denied) && text.contains("denied range"),
                    "{url}: {text}"
                );
            }
        }
    }

    /// A SOCKS5 server for one connection that answers the greeting, reads the
    /// CONNECT request and sends back the destination host it was asked for
    /// (the name, when the client sent a name), then refuses the connection.
    fn socks_that_reports_the_host(
        listener: std::net::TcpListener,
    ) -> std::sync::mpsc::Receiver<String> {
        use std::io::{Read, Write};
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut head = [0_u8; 2];
            let mut methods = [0_u8; 255];
            if stream.read_exact(&mut head).is_err()
                || stream
                    .read_exact(&mut methods[..usize::from(head[1])])
                    .is_err()
                || stream.write_all(&[5, 0]).is_err()
            {
                return;
            }
            let mut request = [0_u8; 4];
            if stream.read_exact(&mut request).is_err() {
                return;
            }
            let host = if request[3] == 3 {
                let mut len = [0_u8; 1];
                let mut name = [0_u8; 255];
                if stream.read_exact(&mut len).is_err()
                    || stream.read_exact(&mut name[..usize::from(len[0])]).is_err()
                {
                    return;
                }
                String::from_utf8_lossy(&name[..usize::from(len[0])]).into_owned()
            } else {
                format!("address type {}", request[3])
            };
            let _ = send.send(host);
            let _ = stream.write_all(&[5, 1, 0, 1, 0, 0, 0, 0, 0, 0]);
        });
        receive
    }

    #[tokio::test]
    async fn a_login_hop_through_tor_checks_literals_and_resolves_no_name() {
        // Tor resolves names itself: a private literal is refused here, a name
        // is not looked up here but handed to the SOCKS proxy as a name.
        let socks = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let socks_url = format!("socks5h://{}", socks.local_addr().unwrap());
        let handed_over = socks_that_reports_the_host(socks);
        let client = AcceleratedClient::new_guarded_tor_at(
            crate::ssrf::SsrfPolicy::deny_all(),
            crate::http_client::Redirects::Follow,
            &socks_url,
        )
        .unwrap();
        let lookups = crate::ssrf::test_lookup::register(
            "onion.mik11427.test",
            std::time::Duration::ZERO,
            vec!["10.0.0.9".parse().unwrap()],
        );

        let literal = login_hop_error(&client, "http://10.0.0.5/session").await;
        assert!(
            format!("{literal:#}").contains("denied range"),
            "{literal:#}"
        );
        let named = login_hop_error(&client, "http://onion.mik11427.test/session").await;
        assert!(!format!("{named:#}").contains("denied"), "{named:#}");
        assert_eq!(
            handed_over.recv_timeout(std::time::Duration::from_secs(10)),
            Ok("onion.mik11427.test".to_owned()),
            "the SOCKS proxy was handed the name"
        );
        assert_eq!(lookups.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// A login of a named session whose host is a name that looks up to a
    /// private address, the lookup held at `gate`'s host. The hop is refused
    /// by the policy once the lookup answers.
    async fn login_hop_to_held_name(host: &str) -> anyhow::Error {
        let login = format!("http://{host}/session");
        let entry = crate::session::build_transient_entry(None, Some(&login)).unwrap();
        let client = AcceleratedClient::from_test_session_denying_private(&entry).unwrap();
        let mut target = SecretTarget {
            login_url: &login,
            action_url: login.clone(),
            content_type: "application/x-www-form-urlencoded",
            transport: SecretTransport::of(&login),
        };
        post_secret(&client, &mut target, &[], "password=hunter2")
            .await
            .expect_err("a private answer is refused")
    }

    #[tokio::test]
    async fn a_login_hop_name_lookup_does_not_stall_the_runtime() {
        // MIK-11424: a slow resolver must not block the thread that runs other
        // tasks. A probe task on this single-threaded runtime can only run
        // while the lookup is awaited. It waits until the resolver is inside
        // its gate, shows it still runs there, then lets the resolver go. A
        // lookup that blocked the thread would end at the gate's own timeout
        // before the probe ran, and the flag would stay false.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        let host = "held-a.mik11424.test";
        let gate =
            crate::ssrf::test_lookup::register_gated(host, vec!["10.0.0.7".parse().unwrap()]);
        let ran_during_lookup = Arc::new(AtomicBool::new(false));
        let probe = tokio::spawn({
            let gate = gate.clone();
            let ran = Arc::clone(&ran_during_lookup);
            async move {
                for _ in 0..5000 {
                    if gate.started() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
                ran.store(gate.started() && !gate.finished(), Ordering::SeqCst);
                gate.release();
            }
        });

        let error = login_hop_to_held_name(host).await;
        probe.await.unwrap();

        let text = format!("{error:#}");
        assert!(text.contains("denied"), "{text}");
        assert!(
            ran_during_lookup.load(Ordering::SeqCst),
            "the runtime was blocked by the lookup"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_login_hop_whose_resolver_never_answers_is_refused_at_the_deadline() {
        // The clock is paused, so the deadline passes as soon as nothing else
        // can run; the held lookup is still waiting at its gate then.
        let host = "held-b.mik11424.test";
        let gate =
            crate::ssrf::test_lookup::register_gated(host, vec!["10.0.0.7".parse().unwrap()]);

        let error = login_hop_to_held_name(host).await;

        // The hop failed because the lookup missed its deadline, not for an
        // unrelated early reason: the resolver was entered (the clock may pass
        // the deadline first, so wait for its thread, bounded) and the refusal
        // names the timeout.
        let text = format!("{error:#}");
        assert!(text.contains("timed out"), "{text}");
        for _ in 0..2000 {
            if gate.started() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(gate.started(), "the resolver was never entered");
        assert!(
            !gate.finished(),
            "the hop waited for the resolver to answer"
        );
        gate.release();
    }

    /// MIK-11437 S4.1: the reply to the second factor is the page a login
    /// ends on, and reports its own status, type and size, not the challenge's.
    #[tokio::test]
    async fn the_mfa_reply_reports_its_own_status_type_and_size() {
        let challenge = r#"<form method="post" action="mfa"><input name="otp"></form>"#;
        let welcome = "<p>Welcome</p>";
        let (base_port, handle) = serve(vec![("/mfa", page(welcome))]).await;
        let entry = format!("http://127.0.0.1:{base_port}/login");
        let from_page = format!("http://127.0.0.1:{base_port}/verify");

        let (_, body, reply) = flow_for(&entry)
            .submit_mfa_page(
                &entry,
                &from_page,
                challenge,
                SecretTransport::of(&entry),
                || Ok("123456".to_owned()),
            )
            .await
            .unwrap();

        handle.await.unwrap();
        assert_eq!(body, welcome);
        assert_eq!(reply.status, Some(200));
        assert_eq!(reply.content_type.as_deref(), Some("text/html"));
        assert_eq!(reply.body_bytes, welcome.len());
    }

    #[tokio::test]
    async fn the_otp_is_posted_into_its_field_and_a_repeat_challenge_fails() {
        let otp_page = r#"<form method="post" action="mfa">
            <input type="hidden" name="authenticity_token" value="t0k">
            <input name="otp"></form>"#;
        let (port, server) = serve(vec![
            ("/ok/mfa", page("<p>Welcome</p>")),
            ("/again/mfa", page(otp_page)),
        ])
        .await;
        let login = format!("http://127.0.0.1:{port}/login");
        let flow = flow_for(&login);
        let otp = || Ok("123456".to_string());
        let any = SecretTransport::of(&login);

        let ok_page = format!("http://127.0.0.1:{port}/ok/verify");
        let accepted = flow.submit_mfa(&login, &ok_page, otp_page, any, otp).await;
        let again_page = format!("http://127.0.0.1:{port}/again/verify");
        let rejected = flow
            .submit_mfa(&login, &again_page, otp_page, any, otp)
            .await;

        let (seen, bodies) = server.await.unwrap();
        assert_eq!(seen, ["POST /ok/mfa", "POST /again/mfa"]);
        let mut fields: Vec<&str> = bodies[0].split('&').collect();
        fields.sort_unstable();
        assert_eq!(fields, ["authenticity_token=t0k", "otp=123456"]);
        assert!(accepted.is_ok());
        let error = rejected.expect_err("the OTP challenge shown again is not a login");
        assert!(
            error.to_string().contains("asked for the OTP again"),
            "{error}"
        );
    }

    #[test]
    fn a_form_target_resolves_against_its_page_on_the_login_host() {
        use std::collections::HashMap;

        let form = Form {
            action: "session".to_string(),
            method: "POST".to_string(),
            enctype: "application/x-www-form-urlencoded".to_string(),
            fields: HashMap::new(),
            hidden_fields: HashMap::new(),
            is_login_form: true,
        };
        let login = "https://github.com/login";
        let target = |page| SecretTarget::for_form(login, page, &form, SecretTransport::of(login));

        let served = target("https://github.com/auth/signin").unwrap();
        assert_eq!(served.action_url, "https://github.com/auth/session");
        // A page on another host, even with a relative action, is refused.
        assert!(target("https://evil.example/signin").is_err());
        // An HTTP page after an HTTPS start is refused.
        assert!(target("http://github.com/auth/signin").is_err());

        // Entered over HTTP, served over HTTPS: an HTTP action is refused.
        let plain = "http://github.com/login";
        let mut to_http = form.clone();
        to_http.action = "http://github.com/session".to_string();
        let page = "https://github.com/login";
        let check = SecretTarget::for_form(plain, page, &to_http, SecretTransport::of(plain));
        assert!(check.is_err());
    }

    #[tokio::test]
    async fn secret_post_is_not_replayed_to_another_host() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let mut requests = 0;
            let wait = std::time::Duration::from_millis(500);
            loop {
                let next = tokio::time::timeout(wait, listener.accept()).await;
                let Ok(Ok((mut socket, _))) = next else {
                    break;
                };
                requests += 1;
                let mut seen = Vec::new();
                let mut buf = [0u8; 1024];
                while !String::from_utf8_lossy(&seen).contains("hunter2") {
                    match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                }
                let reply = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://localhost:{port}/next\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
            requests
        });

        let client = AcceleratedClient::new_http1_only().unwrap();
        let login = format!("http://127.0.0.1:{port}/login");
        let mut target = SecretTarget {
            login_url: &login,
            action_url: login.clone(),
            content_type: "application/x-www-form-urlencoded",
            transport: SecretTransport::of(&login),
        };
        let result = post_secret(&client, &mut target, &[], "password=hunter2").await;

        let error = result.expect_err("redirect to another host must be refused");
        let message = error.to_string();
        assert!(message.contains("Refusing to submit credentials to localhost"));
        assert_eq!(server.await.unwrap(), 1);
    }

    #[tokio::test]
    async fn typed_password_form_is_refused_off_host_or_over_http() {
        use std::collections::HashMap;

        let client = AcceleratedClient::new_http1_only().unwrap();
        let form_to = |action: &str| Form {
            action: action.to_string(),
            method: "POST".to_string(),
            enctype: "application/x-www-form-urlencoded".to_string(),
            fields: HashMap::from([("password".to_string(), "hunter2".to_string())]),
            hidden_fields: HashMap::new(),
            is_login_form: true,
        };
        let login = "https://github.com/login";
        for action in ["https://evil.example/collect", "http://github.com/session"] {
            let result = submit_secret_form(&client, login, login, &form_to(action)).await;
            assert!(result.is_err(), "{action}");
        }

        // Entered over HTTP, but the page was served over HTTPS: no HTTP post.
        let plain = "http://github.com/login";
        let page = "https://github.com/login";
        let form = form_to("http://github.com/session");
        assert!(
            submit_secret_form(&client, plain, page, &form)
                .await
                .is_err()
        );

        // A page served from another host is refused outright.
        let moved = "https://evil.example/login";
        let form = form_to("https://evil.example/session");
        assert!(
            submit_secret_form(&client, login, moved, &form)
                .await
                .is_err()
        );
    }

    fn page(html: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{html}",
            html.len()
        )
    }

    fn redirect(status: &str, location: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nLocation: {location}\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n"
        )
    }

    /// A local server that answers each request with the reply for its path
    /// and returns, once idle, the "METHOD /path" lines and bodies it saw.
    async fn serve(
        routes: Vec<(&'static str, String)>,
    ) -> (u16, tokio::task::JoinHandle<(Vec<String>, Vec<String>)>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (port, serve_with(listener, routes))
    }

    /// A local server that stays up until its owner calls [`Watched::finish`],
    /// so a request that arrives late (after a slow hop) is still recorded and
    /// an idle gap cannot make "nothing arrived" true for the wrong reason.
    struct Watched {
        stop: tokio::sync::oneshot::Sender<()>,
        task: tokio::task::JoinHandle<(Vec<String>, Vec<String>)>,
    }

    impl Watched {
        /// Binds a loopback listener; `routes` may name another `Watched`
        /// server's port, so the listener is bound first by [`Watched::bind`].
        async fn bind() -> (tokio::net::TcpListener, u16) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            (listener, port)
        }

        fn start(listener: tokio::net::TcpListener, routes: Vec<(&'static str, String)>) -> Self {
            let (stop, stopped) = tokio::sync::oneshot::channel();
            let task = serve_until(listener, routes, stopped);
            Self { stop, task }
        }

        /// Call after the login attempt has finished: the "METHOD /path" lines
        /// and the bodies the server saw.
        async fn finish(self) -> (Vec<String>, Vec<String>) {
            let _ = self.stop.send(());
            self.task.await.unwrap()
        }
    }

    /// [`serve`] on a listener bound earlier, for routes that name its port.
    /// It stops after an idle gap, so a flow that leaves this server and comes
    /// back must not use it: that shape lives in [`Watched`].
    fn serve_with(
        listener: tokio::net::TcpListener,
        routes: Vec<(&'static str, String)>,
    ) -> tokio::task::JoinHandle<(Vec<String>, Vec<String>)> {
        tokio::spawn(async move {
            let mut seen = Vec::new();
            let mut bodies = Vec::new();
            let wait = std::time::Duration::from_millis(500);
            while let Ok(Ok((mut socket, _))) = tokio::time::timeout(wait, listener.accept()).await
            {
                answer(&mut socket, &routes, &mut seen, &mut bodies).await;
            }
            (seen, bodies)
        })
    }

    /// [`serve_with`] that keeps accepting until `stop` fires (or is dropped)
    /// instead of after an idle gap. Only [`Watched`] uses it.
    fn serve_until(
        listener: tokio::net::TcpListener,
        routes: Vec<(&'static str, String)>,
        mut stop: tokio::sync::oneshot::Receiver<()>,
    ) -> tokio::task::JoinHandle<(Vec<String>, Vec<String>)> {
        tokio::spawn(async move {
            let mut seen = Vec::new();
            let mut bodies = Vec::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let Ok((mut socket, _)) = accepted else { break };
                        answer(&mut socket, &routes, &mut seen, &mut bodies).await;
                    }
                    _ = &mut stop => break,
                }
            }
            (seen, bodies)
        })
    }

    /// MIK-11427: the cookie fallback replays the login URL. When the flow
    /// already used HTTPS (it can only get there through the allowed `http:80` to
    /// `https:443` upgrade of the same host, which a test cannot bind) and the
    /// replay URL is plain http, the replay would send the client's cookies over
    /// plain HTTP after HTTPS: it is refused before any request. The state is
    /// handed to the fallback directly, for that reason.
    #[tokio::test]
    async fn a_cookie_fallback_after_https_was_used_is_refused_before_any_replay() {
        let (listener, port) = Watched::bind().await;
        let plain = Watched::start(listener, vec![("/login", page("<p>Welcome</p>"))]);
        let url = format!("http://127.0.0.1:{port}/login");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = flow_using(&url, client, Some("sid=abc"))
            .cookie_auth_fallback(&url, SecretTransport::HttpsOnly)
            .await;

        assert!(
            plain.finish().await.0.is_empty(),
            "the replay was sent over plain http after HTTPS"
        );
        let message = format!("{:#}", result.expect_err("the replay must be refused"));
        assert!(
            message.contains("Refusing to replay the session cookies over plain HTTP"),
            "{message}"
        );
    }

    /// Reads one request from `socket`, records it, and writes the route's reply.
    async fn answer(
        socket: &mut tokio::net::TcpStream,
        routes: &[(&'static str, String)],
        seen: &mut Vec<String>,
        bodies: &mut Vec<String>,
    ) {
        use tokio::io::AsyncWriteExt;

        let wait = std::time::Duration::from_millis(500);
        let (head, body) = crate::tls::tests::read_request(socket, wait).await;
        let mut line = head.lines().next().unwrap_or_default().split(' ');
        let (method, path) = (
            line.next().unwrap_or_default(),
            line.next().unwrap_or_default(),
        );
        seen.push(format!("{method} {path}"));
        bodies.push(body);
        if let Some((_, reply)) = routes.iter().find(|(p, _)| *p == path) {
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    }

    fn flow_for(url: &str) -> LoginFlow {
        let credential = Credential {
            title: "Test Site".to_string(),
            username: Some("testuser".to_string()),
            password: Some("hunter2".to_string()),
            url: None,
            totp: None,
            has_totp: false,
            passkey_credential_id: None,
        };
        let host = host_of(url).unwrap();
        let login = SavedLogin::new(credential, HostCheck::Exact, host, "item-1".to_owned());
        let client = AcceleratedClient::new_http1_only().unwrap();
        LoginFlow::new(client, false, None).with_login(login)
    }

    const LOGIN_FORM: &str = r#"<form method="post" action="session">
        <input name="username"><input type="password" name="password"></form>"#;

    /// Records the head (request line and headers) of every request it gets
    /// and answers each from `routes` by path; gives up after 500 ms idle.
    async fn record_heads(
        routes: Vec<(&'static str, String)>,
    ) -> (u16, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::AsyncWriteExt;

        let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind");
        let port = socket.local_addr().expect("local address").port();
        let task = tokio::spawn(async move {
            let mut heads = Vec::new();
            let idle = std::time::Duration::from_millis(500);
            loop {
                let Ok(Ok((mut stream, _))) = tokio::time::timeout(idle, socket.accept()).await
                else {
                    return heads;
                };
                let (head, _) = crate::tls::tests::read_request(&mut stream, idle).await;
                let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
                heads.push(head);
                if let Some((_, reply)) = routes.iter().find(|(p, _)| *p == path) {
                    let _ = stream.write_all(reply.as_bytes()).await;
                }
            }
        });
        (port, task)
    }

    /// Every cookie a request head carries, across all Cookie headers, sorted.
    fn sent_cookies(head: &str) -> Vec<String> {
        let mut cookies: Vec<String> = head
            .lines()
            .skip(1)
            .filter_map(|l| l.split_once(':'))
            .filter(|(k, _)| k.trim().eq_ignore_ascii_case("cookie"))
            .flat_map(|(_, v)| {
                v.split(';')
                    .map(|c| c.trim().to_owned())
                    .collect::<Vec<_>>()
            })
            .collect();
        cookies.sort();
        cookies
    }

    fn page_setting_cookie(cookie: &str, html: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nSet-Cookie: {cookie}\r\nContent-Type: text/html\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{html}",
            html.len()
        )
    }

    /// A flow on `client` with the test login for `url` and `cookies` supplied
    /// the way `nab login --cookies` supplies them.
    fn flow_using(url: &str, client: AcceleratedClient, cookies: Option<&str>) -> LoginFlow {
        let credential = Credential {
            title: "Cookie test".to_string(),
            username: Some("testuser".to_string()),
            password: Some("hunter2".to_string()),
            url: None,
            totp: None,
            has_totp: false,
            passkey_credential_id: None,
        };
        let host = host_of(url).unwrap();
        let saved = SavedLogin::new(credential, HostCheck::Exact, host, "item-2".to_owned());
        LoginFlow::new(client, false, cookies.map(str::to_owned)).with_login(saved)
    }

    fn cookie_routes() -> Vec<(&'static str, String)> {
        vec![
            ("/login", page_setting_cookie("csrf=t1; Path=/", LOGIN_FORM)),
            ("/session", page("<p>Welcome</p>")),
        ]
    }

    fn reply_with_status(status: &str, html: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{html}",
            html.len()
        )
    }

    /// The replay of the browser's cookies (MIK-11414): `url` is fetched on a
    /// client that can carry credentials, with `sid=abc` as the browser's cookie.
    async fn replayed(
        routes: Vec<(&'static str, String)>,
        path: &str,
    ) -> (LoginResult, Vec<String>) {
        let (port, server) = record_heads(routes).await;
        let url = format!("http://127.0.0.1:{port}{path}");
        let client = AcceleratedClient::new_http1_only().unwrap();
        let result = flow_using(&url, client, None)
            .replay_cookies(&url, "sid=abc")
            .await
            .unwrap();
        (result, server.await.unwrap())
    }

    /// MIK-11414.REP.1: the browser's cookies go only to an https login URL.
    #[test]
    fn the_browser_cookies_are_replayed_only_to_an_https_url() {
        assert!(ensure_https_for_replay("https://site.example/login").is_ok());
        for url in [
            "http://site.example/login",
            "ftp://site.example/",
            "not a url",
        ] {
            let error = ensure_https_for_replay(url).expect_err(url);
            assert!(error.to_string().contains("https"), "{url}: {error}");
        }
    }

    #[tokio::test]
    async fn a_replay_answered_with_a_page_that_needs_no_login_is_a_success() {
        let routes = vec![("/home", page("<p>Welcome back</p>"))];
        let (result, heads) = replayed(routes, "/home").await;
        assert!(result.success, "{}", result.message);
        assert_eq!(sent_cookies(&heads[0]), ["sid=abc"]);
    }

    /// MIK-11437 S4.1: a replay reports what its page answered with, whether it
    /// was accepted or not: the status, the type the server declared, and the
    /// bytes downloaded (none for a page that was refused before its body).
    #[tokio::test]
    async fn a_replay_reports_the_status_type_and_size_of_its_page() {
        let html = "<p>Welcome back</p>";
        let (port, server) = record_heads(vec![("/home", page(html))]).await;
        let url = format!("http://127.0.0.1:{port}/home");
        let client = AcceleratedClient::new_http1_only().unwrap();
        let (result, reply) = flow_using(&url, client, None)
            .replay_cookies_page(&url, "sid=abc")
            .await
            .unwrap();
        server.await.unwrap();
        assert!(result.success, "{}", result.message);
        assert_eq!(reply.status, Some(200));
        assert_eq!(reply.content_type.as_deref(), Some("text/html"));
        assert_eq!(reply.body_bytes, html.len());

        let refused = vec![("/home", reply_with_status("403 Forbidden", html))];
        let (port, server) = record_heads(refused).await;
        let url = format!("http://127.0.0.1:{port}/home");
        let client = AcceleratedClient::new_http1_only().unwrap();
        let (result, reply) = flow_using(&url, client, None)
            .replay_cookies_page(&url, "sid=abc")
            .await
            .unwrap();
        server.await.unwrap();
        assert!(!result.success);
        assert_eq!(reply.status, Some(403));
        assert_eq!(reply.body_bytes, 0);
    }

    /// MIK-11414.REP.2: an error status is a failed login, named in the
    /// message, and its body is not read.
    #[tokio::test]
    async fn a_replay_answered_with_an_error_status_is_not_a_login() {
        for status in ["403 Forbidden", "500 Internal Server Error"] {
            let routes = vec![("/home", reply_with_status(status, "<p>Welcome back</p>"))];
            let (result, _) = replayed(routes, "/home").await;
            assert!(!result.success, "{status}: {}", result.message);
            let code = status.split(' ').next().unwrap();
            assert!(
                result.message.contains(code),
                "{status}: {}",
                result.message
            );
            assert!(result.body.is_empty(), "{status}: the body was read");
        }
    }

    /// MIK-11414.REP.2: a 2xx page that still shows the login form is not a
    /// login either, and the message still names the status.
    #[tokio::test]
    async fn a_replay_that_shows_the_login_form_again_is_not_a_login() {
        let routes = vec![("/home", page(LOGIN_FORM))];
        let (result, _) = replayed(routes, "/home").await;
        assert!(!result.success, "{}", result.message);
        assert!(result.message.contains("200"), "{}", result.message);
    }

    /// A redirect to another origin is not followed at all: the page it ends
    /// on proves nothing about the session, and no request reaches it.
    #[tokio::test]
    async fn a_replay_that_ends_on_another_origin_is_not_a_login() {
        // Another origin: the same host on another port.
        let (other_port, other) =
            record_heads(vec![("/public", page("<p>A public page</p>"))]).await;
        let elsewhere = format!("http://127.0.0.1:{other_port}/public");
        let routes = vec![("/home", redirect("302 Found", &elsewhere))];
        let (result, _) = replayed(routes, "/home").await;
        let heads = other.await.unwrap();
        assert!(!result.success, "{}", result.message);
        assert!(result.message.contains("302"), "{}", result.message);
        assert!(heads.is_empty(), "the redirect was followed: {heads:?}");
    }

    /// A page larger than the cap cannot be checked for a login form: the
    /// answer is inconclusive, so not a login. The cap is the fetch cap.
    #[tokio::test]
    async fn a_replay_page_over_the_cap_is_not_accepted() {
        let big = "a".repeat(crate::ssrf::DEFAULT_MAX_BODY_SIZE + 1);
        let routes = vec![("/home", page(&format!("<p>{big}</p>")))];
        let (result, _) = replayed(routes, "/home").await;
        assert!(!result.success, "{}", result.message);
        assert!(result.message.contains("200"), "{}", result.message);
    }

    /// The cap is the shared fetch cap, not a smaller number of its own: a
    /// 3 MiB page is read and judged.
    #[tokio::test]
    async fn a_replay_page_under_the_fetch_cap_is_read_and_judged() {
        let big = "a".repeat(3 * 1024 * 1024);
        let routes = vec![("/home", page(&format!("<p>{big}</p>")))];
        let (result, _) = replayed(routes, "/home").await;
        assert!(result.success, "{}", result.message);
    }

    /// The same host on another port is another origin: the cookies do not go
    /// there, whatever the cookie rules say about ports.
    #[tokio::test]
    async fn a_replay_redirected_to_another_port_of_the_host_sends_no_cookie_there() {
        let (other_port, other) =
            record_heads(vec![("/home", page("<p>Another service</p>"))]).await;
        let elsewhere = format!("http://127.0.0.1:{other_port}/home");
        let routes = vec![("/home", redirect("302 Found", &elsewhere))];
        let (result, _) = replayed(routes, "/home").await;
        let heads = other.await.unwrap();
        assert!(!result.success, "{}", result.message);
        assert!(heads.is_empty(), "the other port was contacted: {heads:?}");
        // The rejection names where the replay was stopped and what to do
        // (MIK-11427), without sending anything there.
        assert!(
            result
                .message
                .contains(&format!("127.0.0.1 port {other_port} (http)"))
                && result.message.contains("nab fetch --cookies")
                && !result.message.contains("--browser"),
            "{}",
            result.message
        );
    }

    /// Nothing usable to replay: no request is made, so a public page cannot
    /// pass for a login.
    #[tokio::test]
    async fn a_replay_with_no_cookie_pair_is_refused_before_any_request() {
        for cookies in ["", "   ", "junk", "; ;"] {
            let (port, server) = record_heads(vec![("/home", page("<p>Public</p>"))]).await;
            let url = format!("http://127.0.0.1:{port}/home");
            let client = AcceleratedClient::new_http1_only().unwrap();
            let result = flow_using(&url, client, None)
                .replay_cookies(&url, cookies)
                .await;
            let heads = server.await.unwrap();
            assert!(result.is_err(), "{cookies:?} was replayed");
            assert!(
                heads.is_empty(),
                "{cookies:?}: a request was made: {heads:?}"
            );
        }
    }

    /// A cookie the site rotated on the first request is not undone by the
    /// fallback: the supplied header is seeded once.
    #[tokio::test]
    async fn the_cookie_fallback_keeps_a_cookie_the_page_rotated() {
        let routes = vec![("/app", page_setting_cookie("seed=2; Path=/", "<p>Home</p>"))];
        let (port, server) = record_heads(routes).await;
        let url = format!("http://127.0.0.1:{port}/app");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = flow_using(&url, client, Some("seed=1")).login(&url).await;

        let heads = server.await.unwrap();
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert_eq!(sent_cookies(&heads[1]), ["seed=2"], "{heads:?}");
        assert!(result.unwrap().success);
    }

    /// `login` in a URL's host or query is not a login page; a path segment is.
    #[tokio::test]
    async fn only_a_login_path_makes_the_final_url_a_login_page() {
        let page_ok = page("<p>Welcome back</p>");
        for path in ["/home?next=%2Flogin", "/home?signin=1"] {
            let routes = vec![(path_route(path), page_ok.clone())];
            let (result, _) = replayed(routes, path).await;
            assert!(result.success, "{path}: {}", result.message);
        }
        for path in ["/login", "/signin", "/login.php"] {
            let routes = vec![(path_route(path), page_ok.clone())];
            let (result, _) = replayed(routes, path).await;
            assert!(!result.success, "{path}: {}", result.message);
            assert!(result.message.contains("200"), "{path}: {}", result.message);
        }
    }

    /// A route key for `record_heads`: the request target as written.
    fn path_route(path: &str) -> &'static str {
        Box::leak(path.to_owned().into_boxed_str())
    }

    /// Serves `bytes` to the first client, then holds the connection open for
    /// `hold` (a body that never finishes) before closing it.
    async fn serve_raw(bytes: Vec<u8>, hold: std::time::Duration) -> u16 {
        use tokio::io::AsyncWriteExt;
        let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind");
        let port = socket.local_addr().expect("local address").port();
        tokio::spawn(async move {
            let Ok((mut stream, _)) = socket.accept().await else {
                return;
            };
            let _ = crate::tls::tests::read_request(&mut stream, hold).await;
            let _ = stream.write_all(&bytes).await;
            tokio::time::sleep(hold).await;
        });
        port
    }

    /// An error status is final before its body is read: a body that never
    /// arrives cannot hold the replay.
    #[tokio::test]
    async fn a_stalled_error_body_does_not_hold_the_replay() {
        let head = "HTTP/1.1 403 Forbidden\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n";
        let port = serve_raw(head.as_bytes().to_vec(), std::time::Duration::from_secs(20)).await;
        let url = format!("http://127.0.0.1:{port}/home");
        let client = AcceleratedClient::new_http1_only().unwrap();
        let flow = flow_using(&url, client, None);
        let replay = flow.replay_cookies(&url, "sid=abc");
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), replay)
            .await
            .expect("the replay waited for the error body")
            .unwrap();
        assert!(
            !result.success && result.message.contains("403"),
            "{}",
            result.message
        );
    }

    /// A body that breaks off after a 2xx is a rejection naming the status,
    /// not a transport error without one.
    #[tokio::test]
    async fn a_page_that_breaks_off_after_a_2xx_is_a_rejection_naming_the_status() {
        let cut = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 1000\r\n\
                   Connection: close\r\n\r\n<p>cut";
        let port = serve_raw(cut.as_bytes().to_vec(), std::time::Duration::ZERO).await;
        let url = format!("http://127.0.0.1:{port}/home");
        let client = AcceleratedClient::new_http1_only().unwrap();
        let result = flow_using(&url, client, None)
            .replay_cookies(&url, "sid=abc")
            .await
            .expect("a read failure is a rejection, not an error");
        assert!(
            !result.success && result.message.contains("200"),
            "{}",
            result.message
        );
    }

    /// Over TLS (the login tests' own fixture): the browser's cookie reaches
    /// an https login origin and the page it answers is a login.
    #[tokio::test]
    async fn a_replay_over_https_sends_the_cookie_and_accepts_a_page_without_a_form() {
        let (port, builder, server) =
            crate::tls::tests::https_login_server(page("<p>Welcome back</p>")).await;
        let client = AcceleratedClient::from_test_builder(builder).unwrap();
        let url = format!("https://localhost:{port}/home");
        let flow = flow_using(&url, client, None);

        // The test does not seed the store: `replay_cookies` must.
        let result = flow.replay_cookies(&url, "sid=abc").await.unwrap();

        let (head, _) = server.await.unwrap();
        assert_eq!(sent_cookies(&head), ["sid=abc"], "{head}");
        assert!(result.success, "{}", result.message);
    }

    /// A same-origin redirect over TLS is followed and still carries the cookie.
    #[tokio::test]
    async fn a_replay_follows_a_same_origin_redirect_over_https_with_the_cookie() {
        let hop = "HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\n\
                   Connection: close\r\n\r\n";
        let ok = page("<p>Welcome back</p>");
        let (port, builder, server) = crate::tls::tests::https_login_server_sequence(
            std::time::Duration::ZERO,
            vec![hop.to_owned(), ok],
        )
        .await;
        let client = AcceleratedClient::from_test_builder(builder).unwrap();
        let url = format!("https://localhost:{port}/home");

        let result = flow_using(&url, client, None)
            .replay_cookies(&url, "sid=abc")
            .await
            .unwrap();

        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        for (head, _) in &seen {
            assert_eq!(sent_cookies(head), ["sid=abc"], "{head}");
        }
        assert!(result.success, "{}", result.message);
    }

    /// A same-origin redirect over TLS deletes the only cookie, then a public
    /// page answers: no request goes out without the session, so the page
    /// never gets to declare a login.
    #[tokio::test]
    async fn a_redirect_that_deletes_the_only_cookie_is_followed_by_no_request() {
        let hop = "HTTP/1.1 302 Found\r\nLocation: /next\r\n\
                   Set-Cookie: sid=; Max-Age=0; Path=/; Secure\r\n\
                   Content-Length: 0\r\nConnection: close\r\n\r\n";
        let public = page("<p>A public page</p>");
        let (port, builder, server) = crate::tls::tests::https_login_server_sequence(
            std::time::Duration::ZERO,
            vec![hop.to_owned(), public],
        )
        .await;
        let client = AcceleratedClient::from_test_builder(builder).unwrap();
        let url = format!("https://localhost:{port}/home");

        let result = flow_using(&url, client, None)
            .replay_cookies(&url, "sid=abc")
            .await
            .unwrap();

        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 1, "a cookieless request went out: {seen:?}");
        assert!(!result.success, "{}", result.message);
    }

    /// The site deleted the supplied cookie on the first request: nothing is
    /// left to replay, so no replay is sent and a public page cannot pass for
    /// a login.
    #[tokio::test]
    async fn a_public_page_after_the_site_deleted_the_cookie_is_not_a_login() {
        let gone = page_setting_cookie("seed=; Max-Age=0; Path=/", "<p>A public page</p>");
        let (port, server) = record_heads(vec![("/app", gone)]).await;
        let url = format!("http://127.0.0.1:{port}/app");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = flow_using(&url, client, Some("seed=1")).login(&url).await;

        let heads = server.await.unwrap();
        assert_eq!(
            heads.len(),
            1,
            "a replay went out without a cookie: {heads:?}"
        );
        assert!(!result.unwrap().success);
    }

    /// A header with no cookie pair never counts as a session: the flow makes
    /// no replay, and the login page request carries no Cookie header.
    #[tokio::test]
    async fn a_header_with_no_cookie_pair_is_no_session_for_the_login_flow() {
        let (port, server) = record_heads(vec![("/app", page("<p>No form</p>"))]).await;
        let url = format!("http://127.0.0.1:{port}/app");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = flow_using(&url, client, Some("junk")).login(&url).await;

        let heads = server.await.unwrap();
        assert_eq!(heads.len(), 1, "{heads:?}");
        assert!(sent_cookies(&heads[0]).is_empty(), "{heads:?}");
        assert!(result.is_err(), "no session and no form must not log in");
    }

    /// Through the login entry point: a client that cannot replay is refused
    /// before any attempt to reach Chrome (the error is about the client, and
    /// says nothing of a missing Chrome, which a later check would hit first).
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn the_browser_login_refuses_an_unsupported_client_before_it_reaches_for_chrome() {
        let supplied = crate::tls::reqwest_builder(crate::tls::Alpn::Http1)
            .build()
            .unwrap();
        let opaque = AcceleratedClient::from_client(supplied).unwrap();
        let url = "https://login.example.com/signin";
        let flow = flow_using(url, opaque, None).with_browser(true);

        let error = flow
            .login(url)
            .await
            .expect_err("an opaque client cannot replay");

        let text = format!("{error:#}");
        assert!(text.contains("cannot submit credentials"), "{text}");
        assert!(!text.contains("Chrome"), "{text}");
    }

    /// The capability check comes before the browser is started: an opaque
    /// client must not cost the user a login in Chrome.
    #[cfg(feature = "browser")]
    #[test]
    fn the_browser_login_checks_the_client_before_it_starts_the_browser() {
        let source = include_str!("login.rs");
        let body = &source[source
            .find("async fn browser_login")
            .expect("browser_login")..];
        let check = body.find("ensure_can_submit_credentials").expect("check");
        let start = body.find("BrowserLogin::connect").expect("connect");
        assert!(
            check < start,
            "the client is checked after Chrome is started"
        );
        assert!(body.find("ensure_https_for_replay").expect("https") < start);
    }

    #[tokio::test]
    async fn round468_supplied_cookies_reach_the_login_page_get() {
        let (port, server) = record_heads(cookie_routes()).await;
        let url = format!("http://127.0.0.1:{port}/login");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = flow_using(&url, client, Some("seed=1")).login(&url).await;

        let heads = server.await.unwrap();
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert_eq!(sent_cookies(&heads[0]), ["seed=1"]);
        assert!(result.unwrap().success);
    }

    #[tokio::test]
    async fn round468_cookie_fallback_keeps_cookies_the_page_set() {
        // No login form: the flow falls back to the supplied cookies. The
        // first GET set `site=2`; the fallback GET must send it too.
        let routes = vec![("/app", page_setting_cookie("site=2; Path=/", "<p>Home</p>"))];
        let (port, server) = record_heads(routes).await;
        let url = format!("http://127.0.0.1:{port}/app");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = flow_using(&url, client, Some("seed=1")).login(&url).await;

        let heads = server.await.unwrap();
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert_eq!(sent_cookies(&heads[1]), ["seed=1", "site=2"]);
        assert!(result.unwrap().success);
    }

    /// Logs in through a named session's client with `seed=1` supplied; the
    /// session already holds `old=0`. The password POST must carry the
    /// session's cookie, the supplied one and the one the login page set.
    async fn assert_session_login_keeps_every_cookie(
        entry: crate::session::SessionEntry,
        port: u16,
        server: tokio::task::JoinHandle<Vec<String>>,
    ) {
        let url = format!("http://127.0.0.1:{port}/login");
        let server_addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let client = AcceleratedClient::from_test_session(&entry, server_addr).unwrap();

        let result = flow_using(&url, client, Some("seed=1")).login(&url).await;

        let heads = server.await.unwrap();
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert_eq!(sent_cookies(&heads[1]), ["csrf=t1", "old=0", "seed=1"]);
        assert!(result.unwrap().success);
    }

    #[tokio::test]
    async fn a_live_named_session_keeps_its_cookies_and_gains_new_ones() {
        let (port, server) = record_heads(cookie_routes()).await;
        let url = format!("http://127.0.0.1:{port}/login");
        let store = crate::session::SessionStore::new();
        let name = "round468-live";
        store
            .get_or_create(name, Some("old=0"), Some(&url))
            .await
            .unwrap();
        let entry = store.get_or_create(name, None, None).await.unwrap();

        assert_session_login_keeps_every_cookie(entry, port, server).await;
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn a_reloaded_named_session_keeps_its_cookies_and_gains_new_ones() {
        let (port, server) = record_heads(cookie_routes()).await;
        let url = format!("http://127.0.0.1:{port}/login");
        let state = tempfile::tempdir().unwrap();
        let saved = crate::session::build_transient_entry(Some("old=0"), Some(&url)).unwrap();
        let entry = crate::session::reloaded_for_test("round468-reloaded", &saved, state.path());

        assert_session_login_keeps_every_cookie(entry, port, server).await;
    }

    /// The cookie fallback on a page served at `/auth` (no "login" in the
    /// URL) must not report a login when the page still asks for one.
    async fn fallback_reports_no_login_for(page_html: &str) {
        let (port, server) = record_heads(vec![("/auth", page(page_html))]).await;
        let url = format!("http://127.0.0.1:{port}/auth");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = flow_using(&url, client, Some("seed=1")).login(&url).await;

        assert_eq!(server.await.unwrap().len(), 2);
        assert!(!result.unwrap().success, "{page_html}");
    }

    #[tokio::test]
    async fn r2_the_cookie_fallback_on_a_captcha_login_page_is_not_a_login() {
        let captcha = format!(r#"{LOGIN_FORM}<div class="g-recaptcha"></div>"#);
        fallback_reports_no_login_for(&captcha).await;
    }

    #[tokio::test]
    async fn r2_the_cookie_fallback_on_an_mfa_page_is_not_a_login() {
        fallback_reports_no_login_for(r#"<form><input name="otp"></form>"#).await;
    }

    #[tokio::test]
    async fn a_named_session_login_falls_back_to_supplied_cookies() {
        let routes = vec![("/app", page_setting_cookie("site=2; Path=/", "<p>Home</p>"))];
        let (port, server) = record_heads(routes).await;
        let url = format!("http://127.0.0.1:{port}/app");
        let entry = crate::session::build_transient_entry(None, Some(&url)).unwrap();
        let server_addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let client = AcceleratedClient::from_test_session(&entry, server_addr).unwrap();

        let result = flow_using(&url, client, Some("seed=1")).login(&url).await;

        let heads = server.await.unwrap();
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert_eq!(sent_cookies(&heads[1]), ["seed=1", "site=2"]);
        assert!(result.unwrap().success);
    }

    #[tokio::test]
    async fn cookie2a1_control_the_site_cookie_alone_reaches_the_post() {
        let (port, server) = record_heads(cookie_routes()).await;
        let url = format!("http://127.0.0.1:{port}/login");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = flow_using(&url, client, None).login(&url).await;

        let heads = server.await.unwrap();
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert_eq!(sent_cookies(&heads[1]), ["csrf=t1"]);
        assert!(result.unwrap().success);
    }

    #[tokio::test]
    async fn cookie2a1_supplied_cookies_do_not_hide_cookies_the_site_sets() {
        let (port, server) = record_heads(cookie_routes()).await;
        let url = format!("http://127.0.0.1:{port}/login");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = flow_using(&url, client, Some("seed=1")).login(&url).await;

        let heads = server.await.unwrap();
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert_eq!(sent_cookies(&heads[1]), ["csrf=t1", "seed=1"]);
        assert!(result.unwrap().success);
    }

    #[tokio::test]
    async fn cookie2a1_session_cookies_seeded_at_the_login_page_reach_the_post() {
        let (port, server) = record_heads(cookie_routes()).await;
        let url = format!("http://127.0.0.1:{port}/login");
        let entry = crate::session::build_transient_entry(Some("seed=1"), Some(&url)).unwrap();
        let server_addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let client = AcceleratedClient::from_test_session(&entry, server_addr).unwrap();

        let result = flow_using(&url, client, None).login(&url).await;

        let heads = server.await.unwrap();
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert_eq!(sent_cookies(&heads[1]), ["csrf=t1", "seed=1"]);
        assert!(result.unwrap().success);
    }

    #[tokio::test]
    async fn login_form_action_resolves_against_the_page_that_served_it() {
        let (port, server) = serve(vec![
            ("/login", redirect("302 Found", "/auth/signin")),
            ("/auth/signin", page(LOGIN_FORM)),
            ("/auth/session", page("<p>Welcome</p>")),
            ("/session", page("<p>Welcome</p>")),
        ])
        .await;
        let url = format!("http://127.0.0.1:{port}/login");

        let result = flow_for(&url).login(&url).await;

        let (seen, _) = server.await.unwrap();
        assert_eq!(
            seen,
            ["GET /login", "GET /auth/signin", "POST /auth/session"]
        );
        assert!(result.unwrap().success);
    }

    #[tokio::test]
    async fn an_mfa_form_is_handled_before_success_is_reported() {
        // The OTP page is at /verify, with no "login" or "sign" in its URL.
        // Its action is off-host, so the MFA step refuses it before any OTP
        // lookup; reaching that refusal proves the MFA step ran.
        let otp_form = r#"<form method="post" action="https://evil.example/otp">
            <input name="otp"></form>"#;
        let (port, server) = serve(vec![
            ("/login", page(LOGIN_FORM)),
            ("/session", redirect("303 See Other", "/verify")),
            ("/verify", page(otp_form)),
        ])
        .await;
        let url = format!("http://127.0.0.1:{port}/login");

        let result = flow_for(&url).login(&url).await;

        let (seen, _) = server.await.unwrap();
        assert_eq!(seen, ["GET /login", "POST /session", "GET /verify"]);
        let error = result.expect_err("an MFA challenge is not a completed login");
        let message = error.to_string();
        assert!(
            message.contains("Refusing to submit credentials to evil.example"),
            "{message}"
        );
    }

    /// A target that posts straight to `url` as the login page.
    fn target_at(url: &str) -> SecretTarget<'_> {
        SecretTarget {
            login_url: url,
            action_url: url.to_owned(),
            content_type: "application/x-www-form-urlencoded",
            transport: SecretTransport::of(url),
        }
    }

    #[tokio::test]
    async fn s2a2_a_redirect_off_host_after_the_password_post_is_never_followed() {
        for status in ["301 Moved Permanently", "302 Found", "303 See Other"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let routes = vec![
                (
                    "/login",
                    redirect(status, &format!("http://localhost:{port}/x")),
                ),
                ("/x", page("<p>elsewhere</p>")),
            ];
            let server = serve_with(listener, routes);
            let login = format!("http://127.0.0.1:{port}/login");
            let client = AcceleratedClient::new_http1_only().unwrap();
            let mut target = target_at(&login);

            let result = post_secret(&client, &mut target, &[], "password=hunter2").await;

            let (seen, _) = server.await.unwrap();
            assert_eq!(seen, ["POST /login"], "{status}: the hop was sent");
            let error = result.expect_err("an off-host hop must be refused");
            let message = error.to_string();
            assert!(
                message.contains("Refusing to submit credentials to localhost"),
                "{status}: {message}"
            );
        }
    }

    #[tokio::test]
    async fn s2a2_a_307_or_308_to_another_port_of_the_host_is_refused() {
        for status in ["307 Temporary Redirect", "308 Permanent Redirect"] {
            let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let other_port = other.local_addr().unwrap().port();
            let other_server = serve_with(other, vec![("/x", page("<p>other</p>"))]);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let to = format!("http://127.0.0.1:{other_port}/x");
            let server = serve_with(listener, vec![("/login", redirect(status, &to))]);
            let login = format!("http://127.0.0.1:{port}/login");
            let client = AcceleratedClient::new_http1_only().unwrap();
            let mut target = target_at(&login);

            let result = post_secret(&client, &mut target, &[], "password=hunter2").await;

            let (seen, _) = server.await.unwrap();
            let (other_seen, other_bodies) = other_server.await.unwrap();
            assert_eq!(seen, ["POST /login"], "{status}");
            assert!(
                other_seen.is_empty() && other_bodies.is_empty(),
                "{status}: the password reached another port: {other_seen:?}"
            );
            let error = result.expect_err("another origin must be refused");
            let message = error.to_string();
            assert!(
                message.contains("Refusing to submit credentials"),
                "{status}: {message}"
            );
        }
    }

    /// MIK-11427: a credential POST answered by a 301, 302 or 303 continues as a
    /// GET, and that GET goes only to an authorized origin. Another port of the
    /// same host is another service: it gets no request (so no cookie of the
    /// login) and its answer cannot touch the login's session.
    #[tokio::test]
    async fn a_post_continuation_to_another_port_of_the_host_is_refused_before_it_is_sent() {
        for status in ["301 Moved Permanently", "302 Found", "303 See Other"] {
            let (other_listener, other_port) = Watched::bind().await;
            let other = Watched::start(other_listener, vec![("/x", page("<p>other</p>"))]);
            let (listener, port) = Watched::bind().await;
            let to = format!("http://127.0.0.1:{other_port}/x");
            let server = Watched::start(listener, vec![("/login", redirect(status, &to))]);
            let login = format!("http://127.0.0.1:{port}/login");
            let client = AcceleratedClient::new_http1_only().unwrap();
            let mut target = target_at(&login);

            let result = post_secret(&client, &mut target, &[], "password=hunter2").await;

            let (seen, _) = server.finish().await;
            let (other_seen, _) = other.finish().await;
            assert_eq!(
                seen,
                ["POST /login"],
                "{status}: the redirect was not issued"
            );
            assert!(
                other_seen.is_empty(),
                "{status}: another port was requested: {other_seen:?}"
            );
            let message = result
                .expect_err("another origin must be refused")
                .to_string();
            let (to_origin, from_origin) = (
                format!("127.0.0.1 port {other_port} (http)"),
                format!("127.0.0.1 port {port} (http)"),
            );
            assert!(
                message.contains("Refusing to submit credentials to")
                    && message.contains(&to_origin)
                    && message.contains(&from_origin)
                    && message.contains("stays on the site it started on"),
                "{status}: {message}"
            );
        }
    }

    /// The same for the second-factor POST: its continuation never leaves the
    /// origin the login started on.
    #[tokio::test]
    async fn an_mfa_continuation_to_another_port_of_the_host_is_refused_before_it_is_sent() {
        let otp_page = r#"<form method="post" action="mfa"><input name="otp"></form>"#;
        let (other_listener, other_port) = Watched::bind().await;
        let other = Watched::start(other_listener, vec![("/x", page("<p>other</p>"))]);
        let (listener, port) = Watched::bind().await;
        let to = format!("http://127.0.0.1:{other_port}/x");
        let server = Watched::start(listener, vec![("/mfa", redirect("303 See Other", &to))]);
        let login = format!("http://127.0.0.1:{port}/login");
        let flow = flow_for(&login);
        let page_url = format!("http://127.0.0.1:{port}/verify");
        let any = SecretTransport::of(&login);

        let result = flow
            .submit_mfa(&login, &page_url, otp_page, any, || Ok("123456".to_owned()))
            .await;

        let (seen, _) = server.finish().await;
        let (other_seen, _) = other.finish().await;
        assert_eq!(seen, ["POST /mfa"], "the redirect was not issued");
        assert!(
            other_seen.is_empty(),
            "another port was requested: {other_seen:?}"
        );
        let message = result
            .expect_err("another origin must be refused")
            .to_string();
        assert!(
            message.contains(&format!("127.0.0.1 port {other_port} (http)"))
                && message.contains(&format!("127.0.0.1 port {port} (http)"))
                && message.contains("stays on the site it started on"),
            "{message}"
        );
    }

    fn password_form(action: &str) -> Form {
        Form {
            action: action.to_string(),
            method: "POST".to_string(),
            enctype: "application/x-www-form-urlencoded".to_string(),
            fields: std::collections::HashMap::from([(
                "password".to_string(),
                "hunter2".to_string(),
            )]),
            hidden_fields: std::collections::HashMap::new(),
            is_login_form: true,
        }
    }

    /// The clients built from reqwest clients the caller supplied: nab cannot
    /// tell what their redirect policy, proxy or cookie jar do.
    fn caller_built_clients() -> Vec<(&'static str, AcceleratedClient)> {
        let plain = || {
            crate::tls::reqwest_builder(crate::tls::Alpn::Http1)
                .build()
                .unwrap()
        };
        vec![
            (
                "from_client",
                AcceleratedClient::from_client(plain()).unwrap(),
            ),
            (
                "from_clients",
                AcceleratedClient::from_clients(plain(), plain()).unwrap(),
            ),
            (
                "from_clients_with_profile",
                AcceleratedClient::from_clients_with_profile(
                    plain(),
                    plain(),
                    crate::random_profile(),
                )
                .unwrap(),
            ),
        ]
    }

    #[tokio::test]
    async fn s2a2_a_caller_built_client_sends_no_password() {
        for (name, client) in caller_built_clients() {
            let (port, server) = serve(vec![("/session", page("<p>Welcome</p>"))]).await;
            let login = format!("http://127.0.0.1:{port}/login");
            let form = password_form(&format!("http://127.0.0.1:{port}/session"));

            let result = submit_secret_form(&client, &login, &login, &form).await;

            let (seen, bodies) = server.await.unwrap();
            assert!(
                seen.is_empty(),
                "{name}: the server got {seen:?} {bodies:?}"
            );
            assert!(result.is_err(), "{name}: the submission reported success");
        }
    }

    #[tokio::test]
    async fn s2a2_a_caller_built_client_with_supplied_cookies_sends_no_request() {
        for (name, client) in caller_built_clients() {
            let (port, server) = serve(cookie_routes()).await;
            let url = format!("http://127.0.0.1:{port}/login");

            let result = flow_using(&url, client, Some("seed=1")).login(&url).await;

            let (seen, _) = server.await.unwrap();
            assert!(seen.is_empty(), "{name}: the server got {seen:?}");
            assert!(result.is_err(), "{name}: the login reported success");
        }
    }

    #[tokio::test]
    async fn s2a2_every_followed_status_makes_one_follow_up_request() {
        // A pin: the base already follows each of these exactly once.
        for status in [
            "301 Moved Permanently",
            "302 Found",
            "303 See Other",
            "307 Temporary Redirect",
            "308 Permanent Redirect",
        ] {
            let (port, server) = serve(vec![
                ("/login", redirect(status, "/next")),
                ("/next", page("<p>next</p>")),
            ])
            .await;
            let login = format!("http://127.0.0.1:{port}/login");
            let client = AcceleratedClient::new_http1_only().unwrap();
            let mut target = target_at(&login);

            let result = post_secret(&client, &mut target, &[], "password=hunter2").await;

            let (seen, bodies) = server.await.unwrap();
            assert_eq!(seen.len(), 2, "{status}: {seen:?}");
            assert_eq!(seen[0], "POST /login", "{status}");
            let replayed = status.starts_with("307") || status.starts_with("308");
            assert_eq!(seen[1].starts_with("POST"), replayed, "{status}: {seen:?}");
            assert_eq!(bodies[1].is_empty(), !replayed, "{status}: {bodies:?}");
            assert!(result.unwrap().status().is_success(), "{status}");
        }
    }

    #[tokio::test]
    async fn s2a2_a_redirect_without_a_location_is_returned_not_followed() {
        for status in [
            "301 Moved Permanently",
            "302 Found",
            "303 See Other",
            "307 Temporary Redirect",
            "308 Permanent Redirect",
        ] {
            let reply =
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let (port, server) = serve(vec![("/login", reply)]).await;
            let login = format!("http://127.0.0.1:{port}/login");
            let client = AcceleratedClient::new_http1_only().unwrap();
            let mut target = target_at(&login);

            let result = post_secret(&client, &mut target, &[], "password=hunter2").await;

            let (seen, _) = server.await.unwrap();
            assert_eq!(seen, ["POST /login"], "{status}");
            assert!(result.is_ok(), "{status}: {:?}", result.as_ref().err());
            let response = result.unwrap();
            assert_eq!(
                response.status().as_u16(),
                status[..3].parse::<u16>().unwrap(),
                "{status}"
            );
        }
    }

    #[tokio::test]
    async fn s2a2_an_https_password_post_is_never_followed_to_plain_http() {
        let (plain_port, plain_server) = serve(vec![("/verify", page("<p>plain</p>"))]).await;
        let to = format!("http://localhost:{plain_port}/verify");
        let (port, builder, https_server) =
            crate::tls::tests::https_login_server(redirect("303 See Other", &to)).await;
        let client = AcceleratedClient::from_test_builder(builder).unwrap();
        let login = format!("https://localhost:{port}/login");
        let mut target = target_at(&login);

        let result = post_secret(&client, &mut target, &[], "password=hunter2").await;

        // Control: the TLS handshake worked and the password POST arrived.
        let (https_head, https_body) = https_server.await.unwrap();
        assert!(https_head.starts_with("POST /login "), "{https_head}");
        assert_eq!(https_body, "password=hunter2");
        let (plain_seen, _) = plain_server.await.unwrap();
        assert!(
            plain_seen.is_empty(),
            "the hop reached plain HTTP: {plain_seen:?}"
        );
        let error = result.expect_err("an HTTPS to HTTP hop must be refused");
        let message = error.to_string();
        assert!(message.contains("over plain HTTP"), "{message}");
    }

    /// MIK-11427 (operator: stop at other sites): a non-browser login never
    /// leaves the origin it started on. A login page that redirects to another
    /// HOST is refused before anything is sent there, and the error says what to
    /// do. `localhost` is another host than `127.0.0.1`.
    #[tokio::test]
    async fn a_login_page_redirect_to_another_host_is_refused_before_it_is_sent() {
        let (other_listener, other_port) = Watched::bind().await;
        let other = Watched::start(other_listener, vec![("/x", page("<p>other</p>"))]);
        let (listener, port) = Watched::bind().await;
        let to = format!("http://localhost:{other_port}/x");
        let server = Watched::start(listener, vec![("/login", redirect("302 Found", &to))]);
        let url = format!("http://127.0.0.1:{port}/login");

        let result = flow_for(&url).login(&url).await;

        assert_eq!(server.finish().await.0, ["GET /login"]);
        let (other_seen, _) = other.finish().await;
        assert!(
            other_seen.is_empty(),
            "another host was requested: {other_seen:?}"
        );
        let message = result.expect_err("the redirect is refused").to_string();
        assert!(
            message.contains("to localhost")
                && message.contains("127.0.0.1 port")
                && message.contains(&format!("localhost port {other_port} (http)"))
                && message.contains("stays on the site it started on"),
            "{message}"
        );
    }

    /// The same for another PORT of the host, with a supplied cookie: the
    /// other service gets no request (so no `Cookie`), and the kept jar is
    /// exactly what it was: the supplied cookie is there, nothing the other
    /// service would have set is.
    #[tokio::test]
    async fn a_login_page_redirect_to_another_port_is_refused_and_the_jar_is_untouched() {
        let other_page = page_setting_cookie("sid=evil; Path=/", "<p>other</p>");
        let (other_listener, other_port) = Watched::bind().await;
        let other = Watched::start(other_listener, vec![("/x", other_page)]);
        let (listener, port) = Watched::bind().await;
        let to = format!("http://127.0.0.1:{other_port}/x");
        let server = Watched::start(listener, vec![("/login", redirect("302 Found", &to))]);
        let url = format!("http://127.0.0.1:{port}/login");
        let client = AcceleratedClient::new_http1_only().unwrap();
        let flow = flow_using(&url, client, Some("sid=abc"));

        let result = flow.login(&url).await;

        assert_eq!(server.finish().await.0, ["GET /login"]);
        let (other_seen, _) = other.finish().await;
        assert!(
            other_seen.is_empty(),
            "another port was requested (with the supplied cookie?): {other_seen:?}"
        );
        let message = result.expect_err("the redirect is refused").to_string();
        assert!(
            message.contains(&format!("127.0.0.1 port {other_port} (http)"))
                && message.contains(&format!("127.0.0.1 port {port} (http)")),
            "{message}"
        );
        let kept = flow
            .client
            .cookie_header_for(&url::Url::parse(&url).unwrap())
            .map(|value| value.to_str().unwrap().to_owned())
            .unwrap_or_default();
        assert!(kept.contains("sid=abc") && !kept.contains("evil"), "{kept}");
        let elsewhere = url::Url::parse(&format!("http://127.0.0.1:{other_port}/x")).unwrap();
        let other_kept = flow
            .client
            .cookie_header_for(&elsewhere)
            .map(|value| value.to_str().unwrap().to_owned())
            .unwrap_or_default();
        assert!(!other_kept.contains("evil"), "{other_kept}");
    }

    /// The forbidden hop named by the TENTH response is refused by name, not
    /// hidden behind the hop limit.
    #[tokio::test]
    async fn the_hop_named_by_the_tenth_page_response_is_refused_by_name() {
        let (other_listener, other_port) = Watched::bind().await;
        let other = Watched::start(other_listener, vec![("/x", page("<p>other</p>"))]);
        let (listener, port) = Watched::bind().await;
        let to = format!("http://127.0.0.1:{other_port}/x");
        let server = Watched::start(
            listener,
            vec![
                ("/login", redirect("302 Found", "/r1")),
                ("/r1", redirect("302 Found", "/r2")),
                ("/r2", redirect("302 Found", "/r3")),
                ("/r3", redirect("302 Found", "/r4")),
                ("/r4", redirect("302 Found", "/r5")),
                ("/r5", redirect("302 Found", "/r6")),
                ("/r6", redirect("302 Found", "/r7")),
                ("/r7", redirect("302 Found", "/r8")),
                ("/r8", redirect("302 Found", "/r9")),
                ("/r9", redirect("302 Found", &to)),
            ],
        );
        let url = format!("http://127.0.0.1:{port}/login");

        let result = flow_for(&url).login(&url).await;

        assert_eq!(
            server.finish().await.0.len(),
            10,
            "the ten own-origin pages"
        );
        let (other_seen, _) = other.finish().await;
        assert!(other_seen.is_empty(), "{other_seen:?}");
        let message = result.expect_err("the tenth hop is refused").to_string();
        assert!(
            message.contains(&format!("127.0.0.1 port {other_port} (http)"))
                && !message.contains("Too many redirects"),
            "{message}"
        );
    }

    /// A page redirect to an HTTPS hop on another origin is refused before it
    /// is sent: the HTTPS server is never contacted.
    #[tokio::test]
    async fn a_login_page_redirect_to_an_https_hop_on_another_origin_is_refused_before_it_is_sent()
    {
        // A bare TCP listener: any connection at all, before TLS, is a contact.
        let https_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let https_port = https_listener.local_addr().unwrap().port();
        let (listener, port) = Watched::bind().await;
        let hop = format!("https://localhost:{https_port}/hop");
        let server = Watched::start(listener, vec![("/login", redirect("302 Found", &hop))]);
        let url = format!("http://127.0.0.1:{port}/login");

        let result = flow_for(&url).login(&url).await;

        assert_eq!(server.finish().await.0, ["GET /login"]);
        let wait = std::time::Duration::from_millis(100);
        assert!(
            tokio::time::timeout(wait, https_listener.accept())
                .await
                .is_err(),
            "the https hop on another origin was contacted (a TCP connection arrived)"
        );
        let message = result.expect_err("the hop is refused").to_string();
        assert!(
            message.contains(&format!("localhost port {https_port} (https)")),
            "{message}"
        );
    }

    /// The page walk, step by step, through the one allowed upgrade and a
    /// refused return: `http:80` (login URL), `https:443` (allowed upgrade of the
    /// same host), then plain http again, which is refused because the walk
    /// already used HTTPS. Ports 80 and 443 cannot be bound in a test, so the
    /// loop's own decision function is driven directly (the live tests above
    /// cover its wiring on other ports).
    #[test]
    fn the_page_walk_keeps_https_once_it_used_the_allowed_upgrade() {
        use super::secret_post::page_hop_step;
        let start = url::Url::parse("http://example.com/login").unwrap();
        let step = |next: &str, transport| {
            page_hop_step(&start, &url::Url::parse(next).unwrap(), transport)
        };
        let plain = SecretTransport::AnyScheme;

        let secured = step("https://example.com/login", plain).expect("the upgrade is allowed");
        assert_eq!(secured, SecretTransport::HttpsOnly);
        let refused = step("http://example.com/back", secured).expect_err("a return to http");
        let text = refused.to_string();
        assert!(
            text.contains("over plain HTTP") && text.contains("stays on the site it started on"),
            "{text}"
        );
        // The same hop is allowed while the walk has not used HTTPS.
        assert!(step("http://example.com/back", plain).is_ok());
        // Another port and another host are refused either way.
        assert!(step("http://example.com:8080/x", plain).is_err());
        assert!(step("https://other.example/x", secured).is_err());
    }

    /// A second service on another port of the loopback host, kept up until
    /// `finish`: its port and its recorder.
    async fn second_service() -> (u16, Watched) {
        let (socket, port) = Watched::bind().await;
        (
            port,
            Watched::start(socket, vec![("/x", page("<p>second</p>"))]),
        )
    }

    /// A refusal names origins and gives fixed advice: no path or query of
    /// either URL (a site can put a token there), and no browser-login advice,
    /// because a browser login stays on the login origin as well.
    #[tokio::test]
    async fn a_redirect_refusal_names_origins_only_and_recommends_no_browser_login() {
        let (second_port, second) = second_service().await;
        let target = format!("http://127.0.0.1:{second_port}/x/SECRETNEXT?q=SECRETQ2");
        let (socket, port) = Watched::bind().await;
        let first = Watched::start(
            socket,
            vec![(
                "/login/SECRETTOKEN?t=SECRETQ1",
                redirect("302 Found", &target),
            )],
        );
        let url = format!("http://127.0.0.1:{port}/login/SECRETTOKEN?t=SECRETQ1");

        let result = flow_for(&url).login(&url).await;

        assert_eq!(
            first.finish().await.0,
            ["GET /login/SECRETTOKEN?t=SECRETQ1"]
        );
        assert!(
            second.finish().await.0.is_empty(),
            "the second service was requested"
        );
        let message = result.expect_err("refused").to_string();
        assert!(message.contains("nab fetch --cookies"), "{message}");
        assert!(
            !message.contains("SECRET") && !message.contains("--browser"),
            "the refusal carries a path, a query or browser-login advice: {message}"
        );
    }

    /// The forbidden continuation named by the TENTH submission response is
    /// refused by name, not hidden behind the hop limit.
    #[tokio::test]
    async fn the_hop_named_by_the_tenth_post_response_is_refused_by_name() {
        let (second_port, second) = second_service().await;
        let end = format!("http://127.0.0.1:{second_port}/x");
        // /login -> /h1 -> ... -> /h9 -> the second service: ten own-origin
        // responses, the tenth of which names the forbidden hop.
        let mut routes = vec![("/login", redirect("302 Found", "/h1"))];
        for step in 1..9 {
            let (here, next) = (format!("/h{step}"), format!("/h{}", step + 1));
            let name: &'static str = Box::leak(here.into_boxed_str());
            routes.push((name, redirect("302 Found", &next)));
        }
        routes.push(("/h9", redirect("302 Found", &end)));
        let (socket, port) = Watched::bind().await;
        let first = Watched::start(socket, routes);
        let login = format!("http://127.0.0.1:{port}/login");
        let client = AcceleratedClient::new_http1_only().unwrap();
        let mut target = target_at(&login);

        let result = post_secret(&client, &mut target, &[], "password=hunter2").await;

        assert_eq!(first.finish().await.0.len(), 10, "the ten own-origin hops");
        assert!(
            second.finish().await.0.is_empty(),
            "the second service was requested"
        );
        let message = result.expect_err("the tenth hop is refused").to_string();
        assert!(
            message.contains(&format!("127.0.0.1 port {second_port} (http)"))
                && !message.contains("Too many redirects"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn r2_a_named_session_login_page_is_approved_before_it_is_fetched() {
        let (port, server) = record_heads(cookie_routes()).await;
        let url = format!("http://127.0.0.1:{port}/login");
        let entry = crate::session::build_transient_entry(None, Some(&url)).unwrap();
        let client = AcceleratedClient::from_session(&entry).unwrap();

        let result = flow_using(&url, client, None).login(&url).await;

        // Loopback is denied for a named session, the first GET included.
        assert_eq!(server.await.unwrap(), Vec::<String>::new());
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn mik11287_a_login_page_redirect_to_a_denied_address_is_never_followed() {
        // The approved server redirects the login page GET to another loopback
        // port, which the SSRF policy denies: that hop is refused by the
        // policy, never requested. The denied listener stays bound for the
        // whole attempt, so a connection would wait in its backlog.
        let denied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hop = format!("http://{}/login", denied.local_addr().unwrap());
        let (port, server) = serve(vec![("/login", redirect("302 Found", &hop))]).await;
        let url = format!("http://127.0.0.1:{port}/login");
        let entry = crate::session::build_transient_entry(None, Some(&url)).unwrap();
        let server_addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let client = AcceleratedClient::from_test_session(&entry, server_addr).unwrap();

        let result = flow_using(&url, client, None).login(&url).await;

        let wait = std::time::Duration::from_millis(100);
        assert!(
            tokio::time::timeout(wait, denied.accept()).await.is_err(),
            "the denied hop was requested"
        );
        assert_eq!(server.await.unwrap().0, ["GET /login"]);
        let message = result.expect_err("the hop is denied").to_string();
        // The origin rule answers before the policy: another port is another
        // origin, so the hop is refused by name (MIK-11427).
        assert!(
            message.contains("Refusing to follow the login page's redirect"),
            "{message}"
        );
    }

    /// MIK-11427 HOP.3: the cookie replay's first request is approved under
    /// the client's own policy too: a replay to a denied address sends nothing.
    #[tokio::test]
    async fn a_cookie_replay_to_a_denied_address_is_refused_on_a_nab_built_client() {
        let (listener, port) = Watched::bind().await;
        let server = Watched::start(listener, vec![("/home", page("<p>Home</p>"))]);
        let url = format!("http://127.0.0.1:{port}/home");
        let client = AcceleratedClient::new_guarded(
            crate::ssrf::SsrfPolicy::deny_all(),
            crate::http_client::Redirects::Follow,
            &crate::http_client::Route::Direct,
        )
        .unwrap();

        let result = flow_using(&url, client, None)
            .replay_cookies(&url, "sid=abc")
            .await;

        assert!(
            server.finish().await.0.is_empty(),
            "the replay reached a denied address"
        );
        let error = result.expect_err("the replay is denied");
        assert!(
            matches!(
                error.downcast_ref::<crate::error::NabError>(),
                Some(crate::error::NabError::SsrfBlocked(_))
            ),
            "expected the SSRF policy's refusal, got: {error:#}"
        );
    }

    #[tokio::test]
    async fn r2_a_303_then_a_307_never_sends_the_password_again() {
        let (port, server) = serve(vec![
            ("/session", redirect("303 See Other", "/step")),
            ("/step", redirect("307 Temporary Redirect", "/final")),
            ("/final", page("<p>Welcome</p>")),
        ])
        .await;
        let login = format!("http://127.0.0.1:{port}/session");
        let client = AcceleratedClient::new_http1_only().unwrap();
        let mut target = target_at(&login);

        let result = post_secret(&client, &mut target, &[], "password=hunter2").await;

        let (seen, bodies) = server.await.unwrap();
        assert_eq!(seen, ["POST /session", "GET /step", "GET /final"]);
        assert_eq!(bodies, ["password=hunter2", "", ""]);
        assert!(result.is_ok(), "{:?}", result.err());
    }

    // ── login_with_password: a typed username and password ──────────────

    /// The name/value pairs of a form body, sorted.
    fn form_pairs(body: &str) -> Vec<(String, String)> {
        let mut pairs: Vec<(String, String)> = url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        pairs.sort();
        pairs
    }

    #[tokio::test]
    async fn typed_g1_a_named_session_login_page_is_approved_before_it_is_fetched() {
        let (port, server) = record_heads(cookie_routes()).await;
        let url = format!("http://127.0.0.1:{port}/login");
        let entry = crate::session::build_transient_entry(None, Some(&url)).unwrap();
        let client = AcceleratedClient::from_session(&entry).unwrap();

        let result = login_with_password(client, &url, "me", "hunter2", None).await;

        // Loopback is denied for a named session, the first GET included.
        assert_eq!(server.await.unwrap(), Vec::<String>::new());
        assert!(result.is_err());
    }

    /// MIK-11427: the typed-password login follows the same rule as the saved-login
    /// one: its page redirect to another port of the host is refused before
    /// it is sent, and the refusal says what to do.
    #[tokio::test]
    async fn typed_a_login_page_redirect_to_another_origin_is_refused_before_it_is_sent() {
        let (other_listener, other_port) = Watched::bind().await;
        let other = Watched::start(other_listener, vec![("/x", page("<p>other</p>"))]);
        let (listener, port) = Watched::bind().await;
        let to = format!("http://127.0.0.1:{other_port}/x");
        let server = Watched::start(listener, vec![("/login", redirect("302 Found", &to))]);
        let url = format!("http://127.0.0.1:{port}/login");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = login_with_password(client, &url, "me", "hunter2", None).await;

        assert_eq!(server.finish().await.0, ["GET /login"]);
        let (other_seen, _) = other.finish().await;
        assert!(
            other_seen.is_empty(),
            "another port was requested: {other_seen:?}"
        );
        let message = result.expect_err("the redirect is refused").to_string();
        assert!(
            message.contains(&format!("127.0.0.1 port {other_port} (http)"))
                && message.contains("stays on the site it started on"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn typed_g5_a_search_form_before_the_login_form_never_gets_the_password() {
        const PAGE: &str = r#"<form method="post" action="search"><input name="q"></form>
            <form method="post" action="session"><input name="username">
            <input type="password" name="password"></form>"#;
        let (port, server) = serve(vec![
            ("/login", page(PAGE)),
            ("/session", page("<p>Welcome</p>")),
        ])
        .await;
        let url = format!("http://127.0.0.1:{port}/login");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = login_with_password(client, &url, "me", "hunter2", None).await;

        let (seen, _) = server.await.unwrap();
        assert_eq!(seen, ["GET /login", "POST /session"]);
        assert!(result.unwrap().success);
    }

    #[tokio::test]
    async fn typed_g6_the_credentials_fill_the_form_s_own_fields_only() {
        const FORM: &str = r#"<form method="post" action="session">
            <input name="auth-email"><input type="password" name="auth-password"></form>"#;
        let (port, server) = serve(vec![
            ("/login", page(FORM)),
            ("/session", page("<p>Welcome</p>")),
        ])
        .await;
        let url = format!("http://127.0.0.1:{port}/login");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = login_with_password(client, &url, "me@example.com", "hunter2", None).await;

        let (seen, bodies) = server.await.unwrap();
        assert_eq!(seen, ["GET /login", "POST /session"]);
        let expected = [
            ("auth-email".to_owned(), "me@example.com".to_owned()),
            ("auth-password".to_owned(), "hunter2".to_owned()),
        ];
        assert_eq!(form_pairs(&bodies[1]), expected);
        assert!(result.unwrap().success);
    }

    #[tokio::test]
    async fn typed_r2b_the_password_goes_to_the_password_input_whatever_its_name() {
        const FORM: &str = r#"<form method="post" action="session">
            <input name="login"><input type="password" name="secret_value"></form>"#;
        let (port, server) = serve(vec![
            ("/login", page(FORM)),
            ("/session", page("<p>Welcome</p>")),
        ])
        .await;
        let url = format!("http://127.0.0.1:{port}/login");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = login_with_password(client, &url, "me", "hunter2", None).await;

        let (seen, bodies) = server.await.unwrap();
        assert_eq!(seen, ["GET /login", "POST /session"]);
        let expected = [
            ("login".to_owned(), "me".to_owned()),
            ("secret_value".to_owned(), "hunter2".to_owned()),
        ];
        assert_eq!(form_pairs(&bodies[1]), expected);
        assert!(result.unwrap().success);
    }

    #[tokio::test]
    async fn typed_r2b_two_unmarked_password_inputs_are_refused_before_sending() {
        const FORM: &str = r#"<form method="post" action="session">
            <input name="username"><input type="password" name="password">
            <input type="password" name="password_confirm"></form>"#;
        let (port, server) = serve(vec![
            ("/login", page(FORM)),
            ("/session", page("<p>Welcome</p>")),
        ])
        .await;
        let url = format!("http://127.0.0.1:{port}/login");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = login_with_password(client, &url, "me", "hunter2", None).await;

        let (seen, _) = server.await.unwrap();
        assert_eq!(seen, ["GET /login"], "nothing is submitted");
        let message = result.expect_err("ambiguous password field").to_string();
        assert!(message.contains("2 password fields"), "{message}");
    }

    #[tokio::test]
    async fn typed_r2b_of_two_password_inputs_the_current_password_one_is_used() {
        const FORM: &str = r#"<form method="post" action="session">
            <input name="username">
            <input type="password" name="new_pw" autocomplete="new-password">
            <input type="password" name="pw" autocomplete="current-password"></form>"#;
        let (port, server) = serve(vec![
            ("/login", page(FORM)),
            ("/session", page("<p>Welcome</p>")),
        ])
        .await;
        let url = format!("http://127.0.0.1:{port}/login");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = login_with_password(client, &url, "me", "hunter2", None).await;

        let (_, bodies) = server.await.unwrap();
        let expected = [
            ("new_pw".to_owned(), String::new()),
            ("pw".to_owned(), "hunter2".to_owned()),
            ("username".to_owned(), "me".to_owned()),
        ];
        assert_eq!(form_pairs(&bodies[1]), expected);
        assert!(result.unwrap().success);
    }

    #[tokio::test]
    async fn typed_g7_supplied_cookies_reach_the_login_page_and_the_post() {
        let (port, server) = record_heads(cookie_routes()).await;
        let url = format!("http://127.0.0.1:{port}/login");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result =
            login_with_password(client, &url, "me", "hunter2", Some("seed=1".to_owned())).await;

        let heads = server.await.unwrap();
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert_eq!(sent_cookies(&heads[0]), ["seed=1"]);
        assert_eq!(sent_cookies(&heads[1]), ["csrf=t1", "seed=1"]);
        assert!(result.unwrap().success);
    }

    #[tokio::test]
    async fn typed_a_login_form_shown_again_is_a_rejected_login() {
        let (port, server) = serve(vec![
            ("/login", page(LOGIN_FORM)),
            ("/session", page(LOGIN_FORM)),
        ])
        .await;
        let url = format!("http://127.0.0.1:{port}/login");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = login_with_password(client, &url, "me", "hunter2", None).await;

        let (seen, _) = server.await.unwrap();
        assert_eq!(seen, ["GET /login", "POST /session"]);
        let message = result.expect_err("not a login").to_string();
        assert!(message.contains("Login rejected"), "{message}");
    }

    #[tokio::test]
    async fn typed_a_named_session_login_sends_the_session_and_site_cookies() {
        let (port, server) = record_heads(cookie_routes()).await;
        let url = format!("http://127.0.0.1:{port}/login");
        let entry = crate::session::build_transient_entry(Some("old=0"), Some(&url)).unwrap();
        let server_addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let client = AcceleratedClient::from_test_session(&entry, server_addr).unwrap();

        let result = login_with_password(client, &url, "me", "hunter2", None).await;

        let heads = server.await.unwrap();
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert_eq!(sent_cookies(&heads[1]), ["csrf=t1", "old=0"]);
        assert!(result.unwrap().success);
    }

    #[test]
    fn test_has_inline_scripts() {
        // HTML with inline script
        let html_with_inline = r"
            <html>
                <head>
                    <script>console.log('hello');</script>
                </head>
                <body></body>
            </html>
        ";
        assert!(LoginFlow::has_inline_scripts(html_with_inline));

        // HTML with external script only - not tested since has_inline_scripts is a heuristic
        // that checks for any <script> tag; QuickJS execution skips external scripts

        // HTML with no scripts
        let html_no_script = r"
            <html>
                <body><p>No scripts here</p></body>
            </html>
        ";
        assert!(!LoginFlow::has_inline_scripts(html_no_script));
    }

    #[test]
    fn test_detect_spa() {
        // SPA with root div and no form
        let spa_html = r#"
            <html>
                <body>
                    <div id="root"></div>
                </body>
            </html>
        "#;
        assert!(LoginFlow::detect_spa(spa_html));

        // Regular HTML with form
        let regular_html = r#"
            <html>
                <body>
                    <form action="/login">
                        <input name="username">
                    </form>
                </body>
            </html>
        "#;
        assert!(!LoginFlow::detect_spa(regular_html));

        // React app marker
        let react_html = r#"
            <html>
                <body>
                    <div id="app"></div>
                </body>
            </html>
        "#;
        assert!(LoginFlow::detect_spa(react_html));
    }

    // MIK-11469: the pages and replies of a login are read under the size cap.

    /// A page (200, `text/html`) of `len` bytes: `LOGIN_FORM` then padding.
    fn page_of(len: usize) -> String {
        let mut html = String::from(LOGIN_FORM);
        html.push_str(&"x".repeat(len - html.len()));
        page(&html)
    }

    fn is_too_large(error: &anyhow::Error) -> bool {
        error.chain().any(|cause| {
            cause
                .downcast_ref::<crate::http_client::BodyTooLarge>()
                .is_some()
        })
    }

    /// A login page over the cap is refused, not read whole and parsed.
    #[tokio::test]
    async fn a_login_page_over_the_cap_is_refused() {
        let cap = crate::ssrf::DEFAULT_MAX_BODY_SIZE;
        let routes = vec![("/login", page_of(cap + 1))];
        let (port, server) = serve(routes).await;
        let url = format!("http://127.0.0.1:{port}/login");

        let error = flow_for(&url)
            .login(&url)
            .await
            .expect_err("a page over the cap is not a login page");
        assert!(is_too_large(&error), "not the typed refusal: {error:#}");
        let (seen, _) = server.await.unwrap();
        assert_eq!(seen, ["GET /login"], "the flow went on past the page");
    }

    /// The reply to the password POST over the cap is refused too, and the
    /// error is the size refusal, not a login verdict.
    #[tokio::test]
    async fn a_login_reply_over_the_cap_is_refused() {
        let cap = crate::ssrf::DEFAULT_MAX_BODY_SIZE;
        let routes = vec![("/login", page(LOGIN_FORM)), ("/session", page_of(cap + 1))];
        let (port, server) = serve(routes).await;
        let url = format!("http://127.0.0.1:{port}/login");

        let error = flow_for(&url)
            .login(&url)
            .await
            .expect_err("a reply over the cap is not a login result");
        assert!(is_too_large(&error), "not the typed refusal: {error:#}");
        let (seen, _) = server.await.unwrap();
        assert_eq!(seen, ["GET /login", "POST /session"]);
    }
}
