//! Elicitation helpers for `nab-mcp`.
//!
//! Contains all interactive prompts sent to the MCP client:
//! - Credential form (username + password)
//! - Credential choice (when multiple 1Password entries match)
//! - OAuth/SSO URL elicitation
//! - Browser cookie-source multi-select
//! - Cookie resolution logic that stitches the above together

use std::collections::BTreeMap;
use std::fmt::Write as FmtWrite;
use std::sync::Arc;

use rust_mcp_sdk::McpServer;
use rust_mcp_sdk::schema::{
    CallToolResult, ElicitFormSchema, ElicitRequestFormParams, ElicitRequestParams,
    ElicitRequestUrlParams, ElicitResultAction, ElicitResultContent, ElicitResultContentPrimitive,
    LegacyTitledEnumSchema, PrimitiveSchemaDefinition, StringSchema, TextContent,
    TitledMultiSelectEnumSchema, TitledMultiSelectEnumSchemaItems,
    TitledMultiSelectEnumSchemaItemsAnyOfItem, schema_utils::CallToolError,
};

use nab::content::ContentRouter;
use nab::{AcceleratedClient, CookieSource};

use crate::structured::truncate_markdown;
use crate::tools::client::{save_login_session, session_login_client};
use crate::tools::get_client;

// ─── Elicitation helpers ──────────────────────────────────────────────────────

/// Ask the user to provide a username and password when no stored credential exists.
pub(crate) async fn elicit_credentials(
    runtime: Option<&Arc<dyn McpServer>>,
    url: &str,
) -> Result<(String, String), CallToolError> {
    crate::ask::refuse_wait()?;
    let runtime = runtime.ok_or_else(|| CallToolError::from_message("MCP runtime required"))?;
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
    properties.insert(
        "password".into(),
        PrimitiveSchemaDefinition::StringSchema(StringSchema::new(
            None,
            Some("Your password".into()),
            None,
            None,
            None,
            Some("Password".into()),
        )),
    );

    let schema =
        ElicitFormSchema::new(properties, vec!["username".into(), "password".into()], None);

    let result = runtime
        .request_elicitation(ElicitRequestParams::FormParams(
            ElicitRequestFormParams::new(
                format!("No stored credentials found for {url}. Please enter your login details:"),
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
            let username = extract_string_field(&content, "username")?;
            let password = extract_string_field(&content, "password")?;
            Ok((username, password))
        }
        ElicitResultAction::Decline | ElicitResultAction::Cancel => {
            Err(CallToolError::from_message("Login cancelled by user"))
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

/// Perform a credential-based login using a manually-provided username + password.
///
/// This path is used when no 1Password entry exists and the user supplies
/// credentials via elicitation.  The `LoginFlow` cannot be used here because
/// it pulls credentials from 1Password internally, so we fall back to the
/// form-submission path (`SubmitTool`-style).
///
/// With a named `session`, the login runs on the session's client, the same
/// checked transport as the 1Password login, so its cookies land in the
/// session, which is saved once the form is submitted.
pub(crate) async fn run_login_with_credentials(
    url: &str,
    username: &str,
    password: &str,
    session: Option<&str>,
    mut output: String,
) -> Result<CallToolResult, CallToolError> {
    // The session's entry is held until the session is saved, so it cannot
    // be evicted while the login runs.
    let held;
    let client = match session {
        Some(name) => {
            held = session_login_client(name, url, &mut output).await?;
            &held.0
        }
        None => get_client().await,
    };
    submit_credentials(client, url, username, password, &mut output).await?;
    if let Some(name) = session {
        save_login_session(name, &mut output).await;
    }
    Ok(CallToolResult::text_content(vec![TextContent::from(
        output,
    )]))
}

/// Fetch the login page with `client`, fill its first form with the
/// credentials and submit it through the checked credential transport; the
/// outcome and the page it led to are added to `output`.
async fn submit_credentials(
    client: &AcceleratedClient,
    url: &str,
    username: &str,
    password: &str,
    output: &mut String,
) -> Result<(), CallToolError> {
    let page = client
        .fetch(url)
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))?;
    // The final URL after redirects: the form is resolved against it, and an
    // HTTPS page forbids posting the password over HTTP.
    let page_url = page.url().to_string();
    let page_html = page
        .text()
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))?;

    // The login form, picked as the 1Password login flow picks it: a search
    // or newsletter form earlier on the page never gets the password.
    let mut form = nab::Form::find_login_form(&page_html)
        .map_err(|e| CallToolError::from_message(e.to_string()))?
        .ok_or_else(|| CallToolError::from_message("No login form found on page"))?;
    let _ = writeln!(output, "   Form: {} {}", form.method, form.action);

    // Best-effort field injection: typical login forms use username/email + password.
    form.fields
        .entry("username".into())
        .or_insert_with(|| username.to_string());
    form.fields
        .entry("email".into())
        .or_insert_with(|| username.to_string());
    form.fields.insert("password".into(), password.to_string());

    // Same protections as the 1Password login flow: only to this page's host
    // and never downgraded to HTTP; a 307/308 resends the form only to the
    // same origin (or port 80 (http) to port 443 (https)), a 301/302/303 follows as a GET
    // without it.
    let response = nab::login::submit_secret_form(client, url, &page_url, &form)
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))?;

    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))?;

    let _ = writeln!(output, "   Status: {status}\n");

    let router = ContentRouter::new();
    let conversion = router
        .convert(body.as_bytes(), "text/html")
        .map_err(|e| CallToolError::from_message(e.to_string()))?;

    output.push_str(&truncate_markdown(&conversion.markdown, 4000));
    Ok(())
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
/// directly.  Otherwise, offer multi-select elicitation so the user can choose
/// one or more browser cookie stores; cookies from all selected stores are
/// concatenated with `"; "` as separator.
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

    let sources = elicit_cookie_sources(runtime, url).await?;
    if sources.is_empty() {
        return Ok(None);
    }

    let domain = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(std::string::ToString::to_string))
        .unwrap_or_default();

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
    use std::time::Duration;

    use nab::AcceleratedClient;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::submit_credentials;

    const LOGIN_PAGE: &str = r#"<form method="post" action="/session"><input name="username"><input type="password" name="password"></form>"#;

    /// Reads one request: the head up to the blank line, then as many body
    /// bytes as its `Content-Length` says, within `deadline`.
    async fn read_request(stream: &mut tokio::net::TcpStream, deadline: Duration) -> String {
        let mut request = Vec::new();
        let read = async {
            let mut buf = [0_u8; 4096];
            loop {
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&request[..end]);
                    let length: usize = head
                        .lines()
                        .filter_map(|l| l.split_once(':'))
                        .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, v)| v.trim().parse().ok())
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
        };
        let _ = tokio::time::timeout(deadline, read).await;
        String::from_utf8_lossy(&request).into_owned()
    }

    /// Serves `/login` (a login form that sets `csrf=t1`) and any other path
    /// as a plain page, until no connection comes for a second; returns each
    /// request it read.
    async fn serve() -> (u16, tokio::task::JoinHandle<Vec<String>>) {
        serve_login_page(LOGIN_PAGE).await
    }

    /// [`serve`] with `login_page` as the page at `/login`.
    async fn serve_login_page(
        login_page: &'static str,
    ) -> (u16, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let idle = Duration::from_secs(1);
            let mut requests = Vec::new();
            while let Ok(Ok((mut stream, _))) = tokio::time::timeout(idle, listener.accept()).await
            {
                let request = read_request(&mut stream, idle).await;
                let (cookie, body) = if request.starts_with("GET /login ") {
                    ("Set-Cookie: csrf=t1; Path=/\r\n", login_page)
                } else {
                    ("", "<p>Welcome</p>")
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n{cookie}\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
                requests.push(request);
            }
            requests
        });
        (port, server)
    }

    /// `METHOD /path` of each request head.
    fn request_lines(heads: &[String]) -> Vec<String> {
        heads
            .iter()
            .map(|head| {
                head.split_whitespace()
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    }

    #[tokio::test]
    async fn an_elicited_login_on_a_session_client_uses_its_checked_transport() {
        let (port, server) = serve().await;
        let url = format!("http://127.0.0.1:{port}/login");
        let entry = nab::session::build_transient_entry(None, Some(&url)).unwrap();
        let client = AcceleratedClient::from_session(&entry).unwrap();

        let result = submit_credentials(&client, &url, "me", "hunter2", &mut String::new()).await;
        // The next request on the session carries what the login page set.
        entry
            .client()
            .get(format!("http://127.0.0.1:{port}/check"))
            .send()
            .await
            .unwrap();

        let heads = server.await.unwrap();
        // The session's SSRF approval refuses the loopback POST before it is
        // sent; the shared client would have sent the password.
        assert!(result.is_err());
        assert_eq!(request_lines(&heads), ["GET /login", "GET /check"]);
        assert!(heads[1].contains("csrf=t1"), "{}", heads[1]);
    }

    #[tokio::test]
    async fn control_an_elicited_login_without_a_session_sends_the_post() {
        let (port, server) = serve().await;
        let url = format!("http://127.0.0.1:{port}/login");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = submit_credentials(&client, &url, "me", "hunter2", &mut String::new()).await;

        let requests = server.await.unwrap();
        assert!(result.is_ok());
        assert_eq!(request_lines(&requests), ["GET /login", "POST /session"]);
        let body = requests[1].split_once("\r\n\r\n").map_or("", |(_, b)| b);
        assert!(body.split('&').any(|f| f == "password=hunter2"), "{body}");
    }

    #[tokio::test]
    async fn g5_an_elicited_login_skips_a_search_form_before_the_login_form() {
        const PAGE: &str = r#"<form method="post" action="/search"><input name="q"></form>
            <form method="post" action="/session"><input name="username">
            <input type="password" name="password"></form>"#;
        let (port, server) = serve_login_page(PAGE).await;
        let url = format!("http://127.0.0.1:{port}/login");
        let client = AcceleratedClient::new_http1_only().unwrap();

        let result = submit_credentials(&client, &url, "me", "hunter2", &mut String::new()).await;

        let requests = server.await.unwrap();
        assert_eq!(request_lines(&requests), ["GET /login", "POST /session"]);
        assert!(result.is_ok());
    }
}
