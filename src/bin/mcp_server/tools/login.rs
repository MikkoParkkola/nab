//! `login` tool — automated website login via 1Password with OAuth/SSO detection.

use std::fmt::Write as FmtWrite;
use std::sync::Arc;

use rust_mcp_sdk::McpServer;
use rust_mcp_sdk::macros::{JsonSchema, mcp_tool};
use rust_mcp_sdk::schema::{
    CallToolResult, ElicitResultAction, TextContent, schema_utils::CallToolError,
};
use serde::{Deserialize, Serialize};

use nab::auth::{Credential, HostCheck, SavedLogin};
use nab::content::ContentRouter;
use nab::login::login_with_password;
use nab::{AcceleratedClient, LoginFlow, OnePasswordAuth};

use crate::elicitation::{
    elicit_credential_choice, elicit_credentials, elicit_oauth_url, is_oauth_redirect,
    oauth_service_name, resolve_login_cookies,
};
use crate::structured::{TOOL_TRUNCATION_LIMIT, truncate_markdown};
use crate::tools::client::{save_login_session, session_login_client};

// ─── Tool definition ─────────────────────────────────────────────────────────

#[mcp_tool(
    name = "login",
    description = "Auto-login to a website using 1Password credentials.

Detects login form, retrieves credentials from 1Password, fills and submits,
handles MFA/2FA with TOTP. Returns the authenticated page content.

Requires: 1Password CLI (op) installed and authenticated.

Returns: Final page content after login (markdown-converted).",
    read_only_hint = false,
    open_world_hint = true
)]
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct LoginTool {
    url: String,
    #[serde(default)]
    cookies: Option<String>,
    /// Named session to store authenticated cookies in after login.
    ///
    /// When set, the login flow uses the session's isolated cookie jar.
    /// All `Set-Cookie` headers from the login flow are automatically stored
    /// in the jar and will be sent on subsequent `fetch` or `submit` calls
    /// that use the same session name — no manual cookie extraction needed.
    /// Session jars are AES-256-GCM encrypted at rest in `~/.nab/sessions/`
    /// on non-Windows platforms.
    ///
    /// Session names: 1-64 chars, alphanumeric + hyphens + underscores.
    #[serde(default)]
    session: Option<String>,
}

impl LoginTool {
    pub async fn run(
        &self,
        runtime: Option<Arc<dyn McpServer>>,
    ) -> Result<CallToolResult, CallToolError> {
        let mut output = format!("🔐 Auto-login: {}\n", self.url);

        // P0: Detect OAuth/SSO redirect URLs and use URL elicitation so the
        // user can complete the flow in their browser rather than via a form.
        if is_oauth_redirect(&self.url) {
            let service = oauth_service_name(&self.url);
            output.push_str("   Detected OAuth/SSO flow — directing to browser\n");
            let action = elicit_oauth_url(runtime.as_ref(), &self.url, &service).await?;
            match action {
                ElicitResultAction::Accept => {
                    output.push_str("   ✅ OAuth flow completed by user\n");
                    output.push_str(
                        "   Note: Reuse the same `session` with the `fetch` tool, or let `fetch` \
                         use the default browser cookies automatically.\n",
                    );
                }
                ElicitResultAction::Decline | ElicitResultAction::Cancel => {
                    output.push_str("   ⚠️ OAuth flow cancelled by user\n");
                }
            }
            return Ok(CallToolResult::text_content(vec![TextContent::from(
                output,
            )]));
        }

        if !OnePasswordAuth::is_available() {
            // Elicit manual credentials when 1Password is unavailable.
            return self
                .log_in_with_entered_password(runtime.as_ref(), output)
                .await;
        }

        // Collect all matching logins to detect ambiguity.
        let op_auth = OnePasswordAuth::new(None);
        let mut all_logins = op_auth
            .get_all_logins_for_url(&self.url)
            .map_err(|e| CallToolError::from_message(e.to_string()))?;

        let index = match all_logins.len() {
            0 => {
                // No stored credentials — elicit from user.
                return self
                    .log_in_with_entered_password(runtime.as_ref(), output)
                    .await;
            }
            1 => 0,
            _ => {
                // Multiple matches — let the user choose via elicitation.
                let message = format!(
                    "Multiple credentials found for {}. Which one would you like to use?",
                    self.url
                );
                let labels = all_logins.iter().map(choice_label).collect();
                elicit_credential_choice(runtime.as_ref(), message, labels).await?
            }
        };
        let login = all_logins.swap_remove(index);

        // Whichever way it was selected, a login saved for a parent domain is
        // used only after the user confirms it.
        if let Some(message) = confirm_text(login.host_check()) {
            let labels = vec!["Use this login".to_owned()];
            elicit_credential_choice(runtime.as_ref(), message, labels).await?;
        }
        let credential = login.credential();
        let _ = writeln!(output, "   Credential: {}", credential.title);

        // Verify we have a usable password before attempting the login flow.
        if credential.password.is_none() {
            return Err(CallToolError::from_message(format!(
                "No password found in credential '{}' for {}",
                credential.title, self.url
            )));
        }

        self.log_in(runtime.as_ref(), Secret::Saved(login), output)
            .await
    }

    /// Ask the user for a username and password, and log in with them.
    async fn log_in_with_entered_password(
        &self,
        runtime: Option<&Arc<dyn McpServer>>,
        output: String,
    ) -> Result<CallToolResult, CallToolError> {
        let (username, password) = elicit_credentials(runtime, &self.url).await?;
        self.log_in(runtime, Secret::Entered { username, password }, output)
            .await
    }

    /// The login itself, the same for a saved and an entered password: the
    /// supplied cookies, the session's client (or a fresh one), the checked
    /// login flow, saving the session and the report.
    async fn log_in(
        &self,
        runtime: Option<&Arc<dyn McpServer>>,
        secret: Secret,
        mut output: String,
    ) -> Result<CallToolResult, CallToolError> {
        // P2: When no explicit cookie source was supplied, offer multi-select
        // so the user can choose one or more browser cookie stores to inject
        // into the login request.  An empty selection means no cookies.
        let resolved_cookies =
            resolve_login_cookies(&self.url, self.cookies.as_deref(), runtime).await?;

        // Build the AcceleratedClient for the login flow.
        // When a session is named, use the session's client and cookie store,
        // so that all Set-Cookie headers from the login flow are stored in the
        // session and available to subsequent fetch/submit calls. Either way
        // the flow adds the supplied cookies to the client's store, never as a
        // fixed Cookie header that would hide cookies the site sets.
        // The session's entry is held until the session is saved, so it
        // cannot be evicted while the login runs.
        let (client, _session) = if let Some(ref session_name) = self.session {
            let (client, entry) =
                session_login_client(session_name, &self.url, &mut output).await?;
            (client, Some(entry))
        } else {
            (
                AcceleratedClient::new().map_err(|e| CallToolError::from_message(e.to_string()))?,
                None,
            )
        };

        // Whatever the site sends back (a page, a redirect URL, an error) may
        // echo the password; none of it may reach the MCP client with it.
        let redact = Redactor::for_secret(&secret);
        let result = match secret {
            // The flow submits exactly the login checked or chosen above.
            Secret::Saved(login) => {
                LoginFlow::new(client, true, resolved_cookies)
                    .with_login(login)
                    .login(&self.url)
                    .await
            }
            Secret::Entered { username, password } => {
                login_with_password(client, &self.url, &username, &password, resolved_cookies).await
            }
        }
        .map_err(|e| CallToolError::from_message(redact.apply(&e.to_string())))?;
        if let Some(ref session_name) = self.session {
            save_login_session(session_name, &mut output).await;
        }

        redacted_report(&self.url, &result, &output, &redact)
    }
}

/// [`login_report`] with the password removed from every part of it.
fn redacted_report(
    url: &str,
    result: &nab::LoginResult,
    output: &str,
    redact: &Redactor,
) -> Result<CallToolResult, CallToolError> {
    let result = nab::LoginResult {
        success: result.success,
        final_url: result.final_url.clone(),
        body: redact.apply(&result.body),
        message: result.message.clone(),
    };
    login_report(&redact.apply(url), &result, redact.apply(output), &|text| {
        redact.apply(text)
    })
}

/// Hides the password a login used from everything the tool returns: its
/// plain form and its URL-encoded forms.
struct Redactor(Vec<zeroize::Zeroizing<String>>);

impl Redactor {
    fn for_secret(secret: &Secret) -> Self {
        let password: &str = match secret {
            Secret::Saved(login) => login.credential().password.as_deref().unwrap_or(""),
            Secret::Entered { password, .. } => password,
        };
        if password.is_empty() {
            return Self(Vec::new());
        }
        // The plain password and the ways a site commonly echoes it back:
        // URL-encoded (either case of the hex digits), HTML-escaped, and as a
        // JSON string. Longest first, so an encoded form is replaced whole.
        let form_encoded: String =
            ::url::form_urlencoded::byte_serialize(password.as_bytes()).collect();
        let percent_encoded = urlencoding::encode(password).into_owned();
        let mut forms = vec![
            password.to_owned(),
            lower_hex_escapes(&form_encoded),
            lower_hex_escapes(&percent_encoded),
            form_encoded,
            percent_encoded,
            html_escaped(password),
            serde_json::to_string(password)
                .map(|json| json.trim_matches('"').to_owned())
                .unwrap_or_default(),
        ];
        forms.retain(|form| !form.is_empty());
        forms.sort_by_key(|form| std::cmp::Reverse(form.len()));
        forms.dedup();
        Self(forms.into_iter().map(zeroize::Zeroizing::new).collect())
    }

    fn apply(&self, text: &str) -> String {
        let replaced = self.0.iter().fold(text.to_owned(), |text, form| {
            text.replace(form.as_str(), "[redacted]")
        });
        let Some(plain) = self.0.last() else {
            return replaced;
        };
        // Any other spelling of the same bytes (odd percent-encoding of
        // characters that need none, for instance) is caught by comparing
        // decoded values: a line that decodes to contain the password goes.
        let hides_password = |line: &str| {
            let spaced = line.replace('+', " ");
            [line, spaced.as_str()].into_iter().any(|candidate| {
                urlencoding::decode(candidate).is_ok_and(|d| d.contains(plain.as_str()))
            })
        };
        replaced
            .split_inclusive('\n')
            .map(|line| {
                if hides_password(line) {
                    "[redacted: this line contained the login password]\n".to_owned()
                } else {
                    line.to_owned()
                }
            })
            .collect()
    }
}

/// `text` with the two hex digits after every `%` in lower case.
fn lower_hex_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut after_percent = 0;
    for c in text.chars() {
        if after_percent > 0 {
            out.push(c.to_ascii_lowercase());
            after_percent -= 1;
        } else {
            out.push(c);
            if c == '%' {
                after_percent = 2;
            }
        }
    }
    out
}

/// `text` as it appears inside HTML text or an attribute.
fn html_escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// The password a login uses.
enum Secret {
    /// A 1Password login, checked or chosen by the user.
    Saved(SavedLogin),
    /// A username and password the user entered.
    Entered {
        username: String,
        password: zeroize::Zeroizing<String>,
    },
}

/// The tool result for a finished login: its outcome (from
/// `LoginResult::success`, with its message), final URL and page, with
/// `scrub` applied to every text the site supplied, as it is finally shown:
/// after the page is converted, which can decode entities that hid a
/// password before.
fn login_report(
    url: &str,
    result: &nab::LoginResult,
    mut output: String,
    scrub: &dyn Fn(&str) -> String,
) -> Result<CallToolResult, CallToolError> {
    let final_url = scrub(&result.final_url);
    let message = scrub(&result.message);
    let _ = writeln!(output, "   Final URL: {final_url}");
    if result.success {
        output.push_str("   Status: ✅ Login successful\n\n");
    } else {
        let _ = writeln!(output, "   Status: ❌ Not logged in: {message}\n");
    }

    let router = ContentRouter::new();
    let content_type = if result.body.starts_with('<') {
        "text/html"
    } else {
        "text/plain"
    };
    let conversion = router
        .convert(result.body.as_bytes(), content_type)
        .map_err(|e| CallToolError::from_message(e.to_string()))?;
    let markdown = scrub(&truncate_markdown(
        &conversion.markdown,
        TOOL_TRUNCATION_LIMIT,
    ));

    output.push_str(&markdown);

    let status = if result.success { "success" } else { "failed" };
    let structured = crate::structured::build_structured([
        ("url", serde_json::Value::String(url.to_owned())),
        ("final_url", serde_json::Value::String(final_url)),
        ("status", serde_json::Value::String(status.to_owned())),
        ("message", serde_json::Value::String(message)),
        ("content", serde_json::Value::String(markdown)),
    ]);
    let mut call_result = CallToolResult::text_content(vec![TextContent::from(output)]);
    call_result.structured_content = Some(structured);
    Ok(call_result)
}

/// The question to ask before a login saved for a parent domain of the
/// visited host is used. It names only the two normalised hosts: item titles
/// and usernames belong to the selection step, not to this approval.
fn confirm_text(check: &HostCheck) -> Option<String> {
    let HostCheck::Confirm {
        saved_host,
        visited_host,
    } = check
    else {
        return None;
    };
    let question = format!("A login saved for {saved_host} was found for {visited_host}. Use it?");
    Some(question)
}

/// What the user sees for one login in a choice prompt.
fn choice_label(login: &SavedLogin) -> String {
    label_text(login.credential(), login.host_check())
}

fn label_text(credential: &Credential, check: &HostCheck) -> String {
    let title = &credential.title;
    let username = credential
        .username
        .as_deref()
        .map(|u| format!(" ({u})"))
        .unwrap_or_default();
    let saved = match check {
        HostCheck::Exact => String::new(),
        HostCheck::Confirm { saved_host, .. } => format!(", saved for {saved_host}"),
    };
    format!("{title}{username}{saved}")
}

#[cfg(test)]
mod tests {
    use crate::elicitation::parse_choice;
    use nab::auth::{Credential, HostCheck};

    use super::{Redactor, Secret, confirm_text, label_text, redacted_report};

    fn parent() -> HostCheck {
        HostCheck::Confirm {
            saved_host: "github.com".to_owned(),
            visited_host: "gist.github.com".to_owned(),
        }
    }

    fn credential(title: &str) -> Credential {
        Credential {
            title: title.to_owned(),
            username: Some("me".to_owned()),
            password: None,
            url: None,
            totp: None,
            has_totp: false,
            passkey_credential_id: None,
        }
    }

    fn report(
        success: bool,
        message: &str,
    ) -> (String, serde_json::Map<String, serde_json::Value>) {
        let result = nab::LoginResult {
            success,
            final_url: "https://example.com/home".to_owned(),
            body: "<p>page</p>".to_owned(),
            message: message.to_owned(),
        };
        let call = redacted_report(
            "https://example.com/login",
            &result,
            "",
            &Redactor(Vec::new()),
        )
        .expect("report builds");
        let text = serde_json::to_string(&call.content).expect("content serialises");
        (text, call.structured_content.expect("structured content"))
    }

    #[test]
    fn login_report_accepted_is_success_with_message() {
        let (text, structured) = report(true, "welcome back");
        assert!(text.contains("Login successful"), "{text}");
        assert!(!text.contains("Not logged in"), "{text}");
        assert_eq!(structured["status"], "success");
        assert_eq!(structured["message"], "welcome back");
    }

    #[test]
    fn login_report_rejected_is_failure_with_message() {
        let (text, structured) = report(false, "login form still present");
        assert!(text.contains("Not logged in"), "{text}");
        assert!(text.contains("login form still present"), "{text}");
        assert!(!text.contains("Login successful"), "{text}");
        assert_eq!(structured["status"], "failed");
        assert_eq!(structured["message"], "login form still present");
    }

    #[test]
    fn a_password_the_site_reflects_never_reaches_the_client() {
        let password = "p@ss w&rd/1";
        let secret = Secret::Entered {
            username: "ann".to_owned(),
            password: zeroize::Zeroizing::new(password.to_owned()),
        };
        let redact = Redactor::for_secret(&secret);
        // The site echoes it plain, form-encoded, percent-encoded (either
        // case of the hex digits) and HTML-escaped.
        let result = nab::LoginResult {
            success: false,
            final_url:
                "https://example.com/login?password=p%40ss+w%26rd%2F1&again=p%40%73s%20w%26rd%2F1"
                    .to_owned(),
            body: format!(
                "<p>Wrong password {password}</p><a href=\"/x?p=p%40ss%20w%26rd%2F1\">\
                 <a href=\"/y?p=p%40ss%20w%26rd%2f1\"><i>p@ss w&amp;rd/1</i>\
                 <p>numeric: p&#64;ss w&amp;rd/1</p>"
            ),
            message: format!("the site said {password}"),
        };
        let call = redacted_report(
            "https://example.com/login",
            &result,
            &format!("typed {password}\n"),
            &redact,
        )
        .expect("report builds");
        let text = serde_json::to_string(&call.content).expect("content serialises");
        let structured = serde_json::to_string(&call.structured_content).expect("structured");
        for shown in [&text, &structured] {
            for form in [
                password,
                "p%40ss+w%26rd%2F1",
                "p%40ss%20w%26rd%2F1",
                "p%40ss%20w%26rd%2f1",
                "p@ss w&amp;rd/1",
                "p%40%73s",
                "p&#64;ss",
            ] {
                assert!(!shown.contains(form), "{form} leaked: {shown}");
            }
            assert!(shown.contains("[redacted]"), "{shown}");
        }
        // And an error text.
        let error = redact.apply(&format!("POST failed: body was password={password}"));
        assert!(
            !error.contains(password) && error.contains("[redacted]"),
            "{error}"
        );
    }

    #[test]
    fn a_short_or_common_password_still_leaves_the_outcome_visible() {
        for password in ["a", "abc", "password"] {
            let secret = Secret::Entered {
                username: "ann".to_owned(),
                password: zeroize::Zeroizing::new(password.to_owned()),
            };
            let redact = Redactor::for_secret(&secret);
            for (success, shown, status) in [
                (true, "Login successful", "success"),
                (false, "Not logged in", "failed"),
            ] {
                let result = nab::LoginResult {
                    success,
                    final_url: "https://example.com/account".to_owned(),
                    body: "<p>welcome back, your password is safe</p>".to_owned(),
                    message: "the account page says abc".to_owned(),
                };
                let call = redacted_report("https://example.com/login", &result, "", &redact)
                    .expect("report builds");
                let text = serde_json::to_string(&call.content).expect("content serialises");
                assert!(text.contains(shown), "{password}: {text}");
                let structured = call.structured_content.expect("structured content");
                assert_eq!(structured["status"], status, "{password}");
            }
        }
    }

    #[test]
    fn only_parent_domain_logins_ask_for_confirmation() {
        assert_eq!(confirm_text(&HostCheck::Exact), None);
        let asked = confirm_text(&parent());
        let expected = "A login saved for github.com was found for gist.github.com. Use it?";
        assert_eq!(asked.as_deref(), Some(expected));
    }

    #[test]
    fn same_title_choices_stay_distinct() {
        let hub = credential("Hub");
        let exact = label_text(&hub, &HostCheck::Exact);
        let parent = label_text(&hub, &parent());
        assert_eq!(exact, "Hub (me)");
        assert_eq!(parent, "Hub (me), saved for github.com");
        assert_eq!(parse_choice("1", 2), Some(1));
        assert_eq!(parse_choice("2", 2), None);
        assert_eq!(parse_choice("Hub", 2), None);
    }
}
