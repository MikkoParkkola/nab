//! Elicitation helpers for `nab-mcp`.
//!
//! Contains all interactive prompts sent to the MCP client:
//! - Username form and loopback password page (the password is never asked in a form)
//! - Credential choice (when multiple 1Password entries match)
//! - OAuth/SSO URL elicitation
//! - Browser cookie-source multi-select
//! - Cookie resolution logic that stitches the above together

use std::collections::BTreeMap;
use std::sync::Arc;

use rust_mcp_sdk::McpServer;
use rust_mcp_sdk::schema::{
    ElicitCompleteParams, ElicitFormSchema, ElicitRequestFormParams, ElicitRequestParams,
    ElicitRequestUrlParams, ElicitResultAction, ElicitResultContent, ElicitResultContentPrimitive,
    LegacyTitledEnumSchema, PrimitiveSchemaDefinition, StringSchema, TitledMultiSelectEnumSchema,
    TitledMultiSelectEnumSchemaItems, TitledMultiSelectEnumSchemaItemsAnyOfItem,
    schema_utils::CallToolError,
};
use zeroize::Zeroizing;

use crate::password_page::PasswordPage;
use nab::CookieSource;

// ─── Elicitation helpers ──────────────────────────────────────────────────────

/// Ask the user to provide a username and password when no stored credential exists.
///
/// The username is not secret and is asked in a form. The password never
/// travels through the MCP client (the spec forbids form-mode elicitation for
/// secrets): the client opens a one-shot loopback page and the password goes
/// from that page straight to nab.
pub(crate) async fn elicit_credentials(
    runtime: Option<&Arc<dyn McpServer>>,
    url: &str,
) -> Result<(String, Zeroizing<String>), CallToolError> {
    elicit_credentials_within(runtime, url, std::time::Duration::from_secs(120)).await
}

/// [`elicit_credentials`] with the wait for the password page bounded by
/// `deadline` (the username form is the client's own prompt and is not timed).
pub(crate) async fn elicit_credentials_within(
    runtime: Option<&Arc<dyn McpServer>>,
    url: &str,
    deadline: std::time::Duration,
) -> Result<(String, Zeroizing<String>), CallToolError> {
    crate::ask::refuse_wait()?;
    let runtime = runtime.ok_or_else(|| CallToolError::from_message("MCP runtime required"))?;
    // Before anything is asked, know that the password can be collected.
    require_password_page(runtime)?;
    // Name the host the password goes to as the browser will resolve it, not
    // the caller's raw string (`https://bank.example@evil.test/` goes to
    // evil.test); with no such host, nothing is asked.
    let site = login_origin(url).ok_or_else(|| {
        CallToolError::from_message("The login URL is not a valid http or https address.")
    })?;
    let username = elicit_username(runtime, url).await?;
    let password = collect_password(runtime, &site, &username, deadline).await?;
    Ok((username, password))
}

const OTHER_ROUTES: &str = "Use a 1Password item, or browser cookies, instead.";

/// A typed password needs a client that can open a URL, in a session where
/// the client's browser and nab share one machine (stdio).
fn require_password_page(runtime: &Arc<dyn McpServer>) -> Result<(), CallToolError> {
    if runtime.session_id().is_some() {
        return Err(CallToolError::from_message(format!(
            "Typed passwords can only be requested in a local stdio session. {OTHER_ROUTES}"
        )));
    }
    let elicitation = runtime
        .client_info()
        .and_then(|info| info.capabilities.elicitation);
    let Some(elicitation) = elicitation.filter(|e| e.url.is_some()) else {
        return Err(CallToolError::from_message(format!(
            "Typed passwords cannot be requested through this client: it does not support \
             URL-mode elicitation. {OTHER_ROUTES}"
        )));
    };
    // The username is asked in a form, so a client that does URL mode only
    // cannot take part either.
    if elicitation.form.is_none() {
        return Err(CallToolError::from_message(format!(
            "Typed passwords need a client that supports both form-mode (for the username) \
             and URL-mode (for the password) elicitation. {OTHER_ROUTES}"
        )));
    }
    Ok(())
}

/// Ask for the (non-secret) username in a form.
async fn elicit_username(runtime: &Arc<dyn McpServer>, url: &str) -> Result<String, CallToolError> {
    let mut properties = BTreeMap::new();
    properties.insert(
        "username".into(),
        PrimitiveSchemaDefinition::StringSchema(StringSchema::new(
            None,
            Some("Your username or email address".into()),
            None,
            None,
            None,
            Some("Username".into()),
        )),
    );
    let schema = ElicitFormSchema::new(properties, vec!["username".into()], None);

    let result = runtime
        .request_elicitation(ElicitRequestParams::FormParams(
            ElicitRequestFormParams::new(
                format!("No stored credentials found for {url}. Please enter your username:"),
                schema,
                None,
                None,
            ),
        ))
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))?;

    match result.action {
        ElicitResultAction::Accept => {
            let content = result.content.unwrap_or_default();
            extract_string_field(&content, "username")
        }
        ElicitResultAction::Decline | ElicitResultAction::Cancel => {
            Err(CallToolError::from_message("Login cancelled by user"))
        }
    }
}

/// The scheme, host and port a login at `url` sends its password to, as a
/// browser resolves them (an IDN host shows as punycode, userinfo is dropped).
fn login_origin(url: &str) -> Option<String> {
    let parsed = ::url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    Some(format!("{}://{host}{port}", parsed.scheme()))
}

/// Serve the one-shot password page and wait, within `deadline`, for the
/// password. An `accept` from the client only means the page was opened, so
/// the wait goes on until the password arrives, the user declines or cancels,
/// the client fails, or the deadline passes. The page closes on every exit,
/// including this future being dropped.
async fn collect_password(
    runtime: &Arc<dyn McpServer>,
    site: &str,
    username: &str,
    deadline: std::time::Duration,
) -> Result<Zeroizing<String>, CallToolError> {
    let (page, mut submitted) = PasswordPage::start(site, username).await.map_err(|e| {
        CallToolError::from_message(format!(
            "nab could not start its local password page (listener error: {:?}). {OTHER_ROUTES}",
            e.kind()
        ))
    })?;
    // Independent of the page token, so the completion notice cannot leak it.
    let id = format!("password-{:016x}", rand::random::<u64>());
    let ask =
        runtime.request_elicitation(ElicitRequestParams::UrlParams(ElicitRequestUrlParams::new(
            id.clone(),
            format!(
                "Enter the password for {username} at the requested site {site} on the page that opens. \
                 It goes to nab directly and never through this chat."
            ),
            page.url().to_owned(),
            None,
            None,
        )));
    let timeout = tokio::time::sleep(deadline);
    let password = await_password(ask, submitted, timeout).await?;
    // The completion notice is best effort and capped at two seconds, so a
    // stalled client cannot keep the login pending.
    let notice = runtime.notify_elicitation_completed(ElicitCompleteParams { elicitation_id: id });
    drop(tokio::time::timeout(std::time::Duration::from_secs(2), notice).await);
    Ok(password)
}

/// The wait for the password page. It ends when the password arrives, the
/// user declines or cancels, the client fails, or `timeout` completes.
async fn await_password(
    ask: impl std::future::Future<
        Output = rust_mcp_sdk::error::SdkResult<rust_mcp_sdk::schema::ElicitResult>,
    >,
    mut submitted: tokio::sync::oneshot::Receiver<Zeroizing<String>>,
    timeout: impl std::future::Future<Output = ()>,
) -> Result<Zeroizing<String>, CallToolError> {
    tokio::pin!(ask);
    tokio::pin!(timeout);
    let mut page_opened = false;
    loop {
        // Polled in this order, so when a cancel, the deadline and a typed
        // password are all ready at once, the password never wins (MIK-11326).
        tokio::select! {
            biased;
            reply = &mut ask, if !page_opened => match reply {
                Ok(r) if matches!(r.action, ElicitResultAction::Accept) => page_opened = true,
                Ok(_) => return Err(CallToolError::from_message("Login cancelled by user")),
                Err(e) => return Err(CallToolError::from_message(e.to_string())),
            },
            () = &mut timeout => {
                return Err(CallToolError::from_message(
                    "Login timed out waiting for the password page",
                ));
            }
            password = &mut submitted => {
                return password.map_err(|_| {
                    CallToolError::from_message("The password page closed before a password arrived")
                });
            }
        }
    }
}

/// Ask the user to pick one of `labels`; returns the chosen index. Options are
/// identified by index, never by label, so equal labels stay distinct.
pub(crate) async fn elicit_credential_choice(
    runtime: Option<&Arc<dyn McpServer>>,
    message: String,
    labels: Vec<String>,
) -> Result<usize, CallToolError> {
    crate::ask::refuse_wait()?;
    let runtime = runtime.ok_or_else(|| CallToolError::from_message("MCP runtime required"))?;
    let count = labels.len();
    let ids: Vec<String> = (0..count).map(|i| i.to_string()).collect();

    let mut properties = BTreeMap::new();
    properties.insert(
        "credential".into(),
        PrimitiveSchemaDefinition::LegacyTitledEnumSchema(LegacyTitledEnumSchema::new(
            ids,
            labels,
            None,
            Some("Select the credential to use for login".into()),
            Some("Credential".into()),
        )),
    );

    let schema = ElicitFormSchema::new(properties, vec!["credential".into()], None);

    let result = runtime
        .request_elicitation(ElicitRequestParams::FormParams(
            ElicitRequestFormParams::new(message, schema, None, None),
        ))
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))?;

    match result.action {
        ElicitResultAction::Accept => {
            let content = result.content.unwrap_or_default();
            let chosen = extract_string_field(&content, "credential")?;
            parse_choice(&chosen, count)
                .ok_or_else(|| CallToolError::from_message("Selected credential not found"))
        }
        ElicitResultAction::Decline | ElicitResultAction::Cancel => {
            Err(CallToolError::from_message("Login cancelled by user"))
        }
    }
}

/// Index named by an option id, if it is one of the `count` offered.
pub(crate) fn parse_choice(id: &str, count: usize) -> Option<usize> {
    id.parse().ok().filter(|i| *i < count)
}

/// Extract a string value from the elicitation response content map.
pub(crate) fn extract_string_field(
    content: &BTreeMap<String, ElicitResultContent>,
    field: &str,
) -> Result<String, CallToolError> {
    match content.get(field) {
        Some(ElicitResultContent::Primitive(ElicitResultContentPrimitive::String(s))) => {
            Ok(s.clone())
        }
        Some(_) => Err(CallToolError::from_message(format!(
            "Unexpected type for elicitation field '{field}'"
        ))),
        None => Err(CallToolError::from_message(format!(
            "Missing required elicitation field '{field}'"
        ))),
    }
}

// ─── OAuth URL elicitation ────────────────────────────────────────────────────

/// Known OAuth/SSO endpoints as `(domain, path prefix, display name)`. The
/// domain matches itself or any subdomain (tenant identity providers such as
/// `acme.okta.com`); an empty prefix means any path.
const OAUTH_ENDPOINTS: &[(&str, &str, &str)] = &[
    ("accounts.google.com", "", "Google"),
    ("github.com", "/login/oauth", "GitHub"),
    ("login.microsoftonline.com", "", "Microsoft"),
    ("appleid.apple.com", "", "Apple"),
    ("facebook.com", "/login", "Facebook"),
    ("twitter.com", "/i/oauth", "X (Twitter)"),
    ("x.com", "/i/oauth", "X (Twitter)"),
    ("linkedin.com", "/oauth", "LinkedIn"),
    ("auth0.com", "", "Auth0"),
    ("okta.com", "", "Okta"),
    ("pingidentity.com", "", "Ping Identity"),
    ("onelogin.com", "", "OneLogin"),
    ("login.live.com", "", "Microsoft"),
];

/// Display name of the known OAuth/SSO endpoint `url` is on, decided on the
/// parsed scheme, host and path, never on a substring of the URL.
fn oauth_endpoint_name(url: &str) -> Option<&'static str> {
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    let path = parsed.path().to_ascii_lowercase();
    OAUTH_ENDPOINTS
        .iter()
        .find(|&&(domain, prefix, _)| {
            let on_domain = host == domain
                || host
                    .strip_suffix(domain)
                    .is_some_and(|sub| sub.ends_with('.'));
            on_domain && path.starts_with(prefix)
        })
        .map(|&(_, _, name)| name)
}

/// Returns `true` when `url` is on a known OAuth/SSO provider endpoint.
pub(crate) fn is_oauth_redirect(url: &str) -> bool {
    oauth_endpoint_name(url).is_some()
}

/// Human-readable service name for the elicitation message, taken from the
/// endpoint that matched, so text elsewhere in the URL cannot change it.
pub(crate) fn oauth_service_name(url: &str) -> String {
    oauth_endpoint_name(url)
        .unwrap_or("the OAuth provider")
        .to_string()
}

/// Send a URL elicitation to guide the user through an OAuth/SSO flow.
///
/// The 2025-11-25 protocol's `ElicitRequestUrlParams` lets the client open a
/// URL directly in the user's browser rather than showing a form.  After the
/// user completes the OAuth flow the server can capture the resulting cookies
/// via a follow-up form elicitation.
///
/// Returns the elicitation result action so the caller can branch on
/// accept/cancel.
pub(crate) async fn elicit_oauth_url(
    runtime: Option<&Arc<dyn McpServer>>,
    oauth_url: &str,
    service_name: &str,
) -> Result<ElicitResultAction, CallToolError> {
    crate::ask::refuse_wait()?;
    let runtime = runtime.ok_or_else(|| CallToolError::from_message("MCP runtime required"))?;
    // elicitation_id must be unique per request; use a short random suffix.
    let elicitation_id = format!(
        "oauth-{}-{}",
        service_name,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_millis())
    );

    let result = runtime
        .request_elicitation(ElicitRequestParams::UrlParams(ElicitRequestUrlParams::new(
            elicitation_id,
            format!(
                "OAuth login required for {service_name}. \
                     Please complete the sign-in in your browser. \
                     The page will reload once authentication is complete."
            ),
            oauth_url.to_string(),
            None,
            None,
        )))
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))?;

    Ok(result.action)
}

// ─── Cookie resolution ───────────────────────────────────────────────────────

/// Resolve the cookie header to use for login.
///
/// When `explicit_cookies` is provided (the tool's `cookies` parameter), use it
/// directly.  Otherwise, for an HTTPS login URL, offer multi-select
/// elicitation so the user can choose one or more browser cookie stores;
/// cookies from all selected stores are concatenated with `"; "` as
/// separator. A plain-HTTP login gets no browser cookies, and is not asked
/// for them: they are picked by host name, and over HTTP they would go out
/// in cleartext.
///
/// # Errors
///
/// Returns `CallToolError` if the elicitation RPC fails.
pub(crate) async fn resolve_login_cookies(
    url: &str,
    explicit_cookies: Option<&str>,
    runtime: Option<&Arc<dyn McpServer>>,
) -> Result<Option<String>, CallToolError> {
    if let Some(cookie) = explicit_cookies {
        return Ok(Some(cookie.to_string()));
    }
    let Some(domain) = browser_cookie_host(url) else {
        return Ok(None);
    };

    let sources = elicit_cookie_sources(runtime, url).await?;
    if sources.is_empty() {
        return Ok(None);
    }

    let combined = sources
        .iter()
        .filter_map(|s| {
            let source = CookieSource::from_browser_name(s);
            source.get_cookie_header(&domain).ok()
        })
        .collect::<Vec<_>>()
        .join("; ");

    Ok(if combined.is_empty() {
        None
    } else {
        Some(combined)
    })
}

/// The host whose browser cookies a login at `url` may use: only an HTTPS
/// URL's, so cookies picked by host name never go out over plain HTTP.
fn browser_cookie_host(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    url.host_str().map(str::to_owned)
}

// ─── Multi-select cookie source elicitation ───────────────────────────────────

/// Ask the user which browser cookie stores to use for the login, allowing
/// multiple sources to be selected simultaneously.
///
/// Uses `TitledMultiSelectEnumSchema` from the 2025-11-25 protocol spec.
/// Returns the selected browser names (e.g. `["brave", "chrome"]`).
pub(crate) async fn elicit_cookie_sources(
    runtime: Option<&Arc<dyn McpServer>>,
    url: &str,
) -> Result<Vec<String>, CallToolError> {
    crate::ask::refuse_wait()?;
    let runtime = runtime.ok_or_else(|| CallToolError::from_message("MCP runtime required"))?;
    let options: &[(&str, &str)] = &[
        ("brave", "Brave Browser"),
        ("chrome", "Google Chrome"),
        ("firefox", "Mozilla Firefox"),
        ("safari", "Apple Safari"),
    ];

    let items = TitledMultiSelectEnumSchemaItems {
        any_of: options
            .iter()
            .map(
                |&(value, label)| TitledMultiSelectEnumSchemaItemsAnyOfItem {
                    const_: value.to_string(),
                    title: label.to_string(),
                },
            )
            .collect(),
    };

    let multi_select = TitledMultiSelectEnumSchema::new(
        vec!["brave".to_string()], // default: Brave
        items,
        Some("Cookie stores to import for authentication".into()),
        None, // max_items
        None, // min_items
        Some("Cookie Sources".into()),
    );

    let mut properties = BTreeMap::new();
    properties.insert(
        "sources".into(),
        PrimitiveSchemaDefinition::TitledMultiSelectEnumSchema(multi_select),
    );

    let schema = ElicitFormSchema::new(properties, vec!["sources".into()], None);

    let result = runtime
        .request_elicitation(ElicitRequestParams::FormParams(
            ElicitRequestFormParams::new(
                format!(
                    "Which browser cookie stores should be used for login to {url}? \
                 Select all that apply."
                ),
                schema,
                None,
                None,
            ),
        ))
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))?;

    match result.action {
        ElicitResultAction::Accept => {
            // The multi-select result comes back as a JSON array of selected values.
            // The SDK encodes it as ElicitResultContent::Primitive::String (JSON-serialised
            // array) or as individual entries — extract and decode defensively.
            let content = result.content.unwrap_or_default();
            let sources = extract_multiselect_field(&content, "sources");
            Ok(sources)
        }
        ElicitResultAction::Decline | ElicitResultAction::Cancel => {
            // User skipped — return empty list so caller can fall back to no cookies.
            Ok(vec![])
        }
    }
}

/// Extract a multi-select field (array of strings) from elicitation result content.
///
/// Clients MAY encode the array as a JSON string `"[\"a\",\"b\"]"` or as a
/// comma-separated string `"a,b"`.  Both forms are handled here.  Returns an
/// empty `Vec` when the field is absent or has an unexpected type.
pub(crate) fn extract_multiselect_field(
    content: &BTreeMap<String, ElicitResultContent>,
    field: &str,
) -> Vec<String> {
    match content.get(field) {
        Some(ElicitResultContent::Primitive(ElicitResultContentPrimitive::String(s))) => {
            // Try JSON array first.
            if let Ok(vals) = serde_json::from_str::<Vec<String>>(s) {
                return vals;
            }
            // Fall back to comma-separated.
            s.split(',')
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .collect()
        }
        Some(_) | None => vec![],
    }
}

#[cfg(test)]
mod tests {
    use rust_mcp_sdk::error::SdkResult;
    use rust_mcp_sdk::schema::{ElicitResult, ElicitResultAction};
    use zeroize::Zeroizing;

    use super::{await_password, browser_cookie_host, login_origin, resolve_login_cookies};

    fn reply(action: ElicitResultAction) -> SdkResult<ElicitResult> {
        Ok(ElicitResult {
            action,
            content: None,
            meta: None,
        })
    }

    /// A page that already holds a typed password.
    fn typed(password: &str) -> tokio::sync::oneshot::Receiver<Zeroizing<String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        assert!(tx.send(Zeroizing::new(password.to_owned())).is_ok());
        rx
    }

    /// MIK-11326.OAUTH.4. The deadline and the password are both ready: the
    /// deadline wins, in a fixed order. The 200 repeats are only the RED proof
    /// against an unbiased `select!`, which picks a ready arm at random; the
    /// biased order does not need them.
    #[tokio::test]
    async fn a_password_cannot_win_after_the_deadline() {
        for _ in 0..200 {
            let err = await_password(
                std::future::pending::<SdkResult<ElicitResult>>(),
                typed("hunter2"),
                std::future::ready(()),
            )
            .await
            .expect_err("the deadline had passed");
            assert!(err.to_string().contains("timed out"), "{err}");
        }
    }

    /// MIK-11326.OAUTH.4. A cancel and a typed password are both ready: the
    /// cancel wins. The repeats are the RED proof, as above.
    #[tokio::test]
    async fn a_password_cannot_win_after_a_cancel() {
        for _ in 0..200 {
            let err = await_password(
                std::future::ready(reply(ElicitResultAction::Cancel)),
                typed("hunter2"),
                std::future::pending::<()>(),
            )
            .await
            .expect_err("the user had cancelled");
            assert!(err.to_string().contains("cancelled"), "{err}");
        }
    }

    #[tokio::test]
    async fn a_password_alone_is_returned() {
        let password = await_password(
            std::future::ready(reply(ElicitResultAction::Accept)),
            typed("hunter2"),
            std::future::pending::<()>(),
        )
        .await
        .expect("the password arrives");
        assert_eq!(password.as_str(), "hunter2");
    }

    #[test]
    fn the_password_page_names_the_host_the_password_goes_to() {
        assert_eq!(
            login_origin("https://bank.example.com@evil.test/login?x=1").as_deref(),
            Some("https://evil.test")
        );
        assert_eq!(
            login_origin("http://localhost:8080/a").as_deref(),
            Some("http://localhost:8080")
        );
        assert_eq!(
            login_origin("https://bücher.example/").as_deref(),
            Some("https://xn--bcher-kva.example")
        );
        assert_eq!(login_origin("not a url"), None);
        assert_eq!(login_origin("file:///etc/passwd"), None);
        assert_eq!(login_origin("ftp://example.com/"), None);
    }

    #[test]
    fn browser_cookies_are_offered_only_for_an_https_login() {
        assert_eq!(
            browser_cookie_host("https://example.com/login").as_deref(),
            Some("example.com")
        );
        assert_eq!(browser_cookie_host("http://example.com/login"), None);
        assert_eq!(browser_cookie_host("not a url"), None);
    }

    #[tokio::test]
    async fn a_plain_http_login_is_not_asked_for_browser_cookies() {
        // No runtime: asking would fail, so Ok(None) shows nothing was asked.
        let cookies = resolve_login_cookies("http://example.com/login", None, None).await;
        assert!(matches!(cookies, Ok(None)));
        let asked = resolve_login_cookies("https://example.com/login", None, None).await;
        assert!(asked.is_err(), "an HTTPS login still asks");
    }
}
