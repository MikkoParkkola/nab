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
use nab::login::login_with_password;
use nab::{AcceleratedClient, LoginFlow, OnePasswordAuth};

use crate::elicitation::{
    elicit_credential_choice, elicit_credentials, elicit_oauth_url, is_oauth_redirect,
    oauth_service_name, resolve_login_cookies,
};
use crate::helpers::validate_tool_url;
use crate::tools::client::{save_login_session, session_login_client};

// ─── Tool definition ─────────────────────────────────────────────────────────

#[mcp_tool(
    name = "login",
    description = "Auto-login to a website.

Detects the login form and signs in with a 1Password login (MFA/2FA with TOTP
is handled); when no login is saved, asks the user for a username, then for the
password on a page nab opens in their browser (that needs a local stdio session
and a client that supports URL-mode elicitation).

The login stays on the site of the URL you give, before and after the form: a
redirect to another site, port or scheme stops with an error that names it (the
one exception, for the form login only: plain HTTP on port 80 may move to HTTPS
on port 443 of the same host). A sign-on that passes through another site needs
the user to sign in in their own browser; then `fetch` the https page with their
cookies.

Result: a status of success, failed or unverified, the final URL, and whether the
named `session` was saved. Give an OAuth/SSO URL and the user is asked to sign
in through their browser; if they accept, the status is `unverified` (nab never
sees that sign-in end) and a named `session` is not touched. Only after a
successful password login: the page itself is not returned, so call `fetch`
with the same `session` to read it.",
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
        // The login URL comes from the agent: the same SSRF check as every
        // other tool, before any lookup or request (MIK-11287).
        validate_tool_url(&self.url)?;
        let mut output = format!("🔐 Auto-login: {}\n", self.url);

        // P0: Detect OAuth/SSO redirect URLs and use URL elicitation so the
        // user can complete the flow in their browser rather than via a form.
        if is_oauth_redirect(&self.url) {
            let service = oauth_service_name(&self.url);
            output.push_str("   Detected OAuth/SSO flow — directing to browser\n");
            let action = elicit_oauth_url(runtime.as_ref(), &self.url, &service).await?;
            return oauth_result(&self.url, self.session.as_deref(), action, output);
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

        // The session's entry is held until the session is saved, so it
        // cannot be evicted while the login runs.
        let (client, _session) =
            login_client(self.session.as_deref(), &self.url, &mut output).await?;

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
        // `Some((name, saved))` when the login ran in a named session.
        let session = match self.session {
            Some(ref name) => {
                let saved = save_login_session(name, &mut output).await;
                Some((name.as_str(), saved))
            }
            None => None,
        };

        redacted_report(&self.url, &result, &output, session, &redact)
    }
}

/// The client a login runs on, with the session entry it uses. When a
/// session is named, its client and cookie store, so that all Set-Cookie
/// headers from the login flow are stored in the session and available to
/// subsequent fetch/submit calls. Either way the flow adds the supplied
/// cookies to the client's store, never as a fixed Cookie header that would
/// hide cookies the site sets. Without a name, a one-off session's client,
/// so every hop of the login (the first GET, each redirect and the password
/// POST) is approved under the SSRF policy and pinned, as for a named one.
async fn login_client(
    session: Option<&str>,
    url: &str,
    output: &mut String,
) -> Result<(AcceleratedClient, nab::session::SessionEntry), CallToolError> {
    if let Some(name) = session {
        return session_login_client(name, url, output).await;
    }
    let to_error = |e: anyhow::Error| CallToolError::from_message(e.to_string());
    let entry = nab::session::build_transient_entry(None, Some(url)).map_err(to_error)?;
    let client = AcceleratedClient::from_session(&entry).map_err(to_error)?;
    Ok((client, entry))
}

/// How a login ended, as the tool reports it. `Unverified` is for a flow nab
/// started but cannot see the end of (the user accepted the prompt to sign in
/// through their browser): it is never reported as `Success`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoginStatus {
    Success,
    Failed,
    Unverified,
}

impl LoginStatus {
    fn of(result: &nab::LoginResult) -> Self {
        if result.success {
            Self::Success
        } else {
            Self::Failed
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Unverified => "unverified",
        }
    }
}

/// The tool result for an OAuth/SSO login URL once the browser prompt was
/// answered. Opening the browser proves nothing about a login, so an accept
/// is `Unverified` and nothing is saved; a decline or cancel is `Failed`.
fn oauth_result(
    url: &str,
    session: Option<&str>,
    action: ElicitResultAction,
    output: String,
) -> Result<CallToolResult, CallToolError> {
    let (status, message) = match action {
        ElicitResultAction::Accept => (
            LoginStatus::Unverified,
            "The user accepted the browser sign-in prompt. nab did not see the sign-in finish, \
             so this is not a confirmed login.",
        ),
        ElicitResultAction::Decline | ElicitResultAction::Cancel => {
            (LoginStatus::Failed, "OAuth flow cancelled by user")
        }
    };
    let result = nab::LoginResult {
        success: false,
        final_url: String::new(),
        body: String::new(),
        message: message.to_owned(),
    };
    login_report(
        url,
        &result,
        output,
        status,
        session.map(|name| (name, false)),
    )
}

/// `text` as is, or empty when hiding the password would change it.
fn blank_if_redacted(redact: &Redactor, text: &str) -> String {
    if redact.apply(text) == text {
        text.to_owned()
    } else {
        String::new()
    }
}

/// [`login_report`] with the password removed from the texts a site can
/// influence: the final URL and the message (errors get the same treatment).
fn redacted_report(
    url: &str,
    result: &nab::LoginResult,
    output: &str,
    session: Option<(&str, bool)>,
    redact: &Redactor,
) -> Result<CallToolResult, CallToolError> {
    let result = nab::LoginResult {
        success: result.success,
        final_url: blank_if_redacted(redact, &safe_final_url(url, &result.final_url)),
        body: String::new(),
        message: redact.apply(&result.message),
    };
    // Redaction must not rewrite a URL (the host the same-host check pinned,
    // or the login URL): if it would change anything, none is reported.
    let shown_url = blank_if_redacted(redact, url);
    login_report(
        &shown_url,
        &result,
        redact.apply(output),
        LoginStatus::of(&result),
        session,
    )
}

/// Where a login ended, as the tool reports it: the origin of the landing page
/// and nothing of its path, query or fragment (a session token or a code can
/// sit there), and empty when it ended on a host other than the one asked for.
fn safe_final_url(login_url: &str, final_url: &str) -> String {
    let (Ok(login), Ok(mut end)) = (::url::Url::parse(login_url), ::url::Url::parse(final_url))
    else {
        return String::new();
    };
    if login.host_str().is_none() || login.host_str() != end.host_str() {
        return String::new();
    }
    end.set_query(None);
    end.set_fragment(None);
    let _ = end.set_username("");
    let _ = end.set_password(None);
    end.to_string()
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
            crate::password_page::escape(password),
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
        self.0.iter().fold(text.to_owned(), |text, form| {
            text.replace(form.as_str(), "[redacted]")
        })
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

/// The tool result for a finished login. It holds only what nab itself
/// builds: the outcome (from `LoginResult::success`, with its message), the
/// final URL, whether the named session was saved, and how to read the
/// page. The page is not returned: a site can hide the password in text it
/// serves, so the page is read by a separate `fetch` on the saved session
/// (`fetch` resolves the same session store entry by name:
/// `tools/client.rs` `resolve_session` and `session_login_client`).
/// `session` is the session's name and whether it was saved.
fn login_report(
    url: &str,
    result: &nab::LoginResult,
    mut output: String,
    status: LoginStatus,
    session: Option<(&str, bool)>,
) -> Result<CallToolResult, CallToolError> {
    let _ = writeln!(output, "   Final URL: {}", result.final_url);
    match status {
        LoginStatus::Success => output.push_str("   Status: ✅ Login successful\n"),
        LoginStatus::Failed => {
            let _ = writeln!(output, "   Status: ❌ Not logged in: {}", result.message);
        }
        LoginStatus::Unverified => {
            let _ = writeln!(output, "   Status: ⚠️ Not verified: {}", result.message);
        }
    }
    // How to read the signed-in page is said only after a login that worked,
    // never after a failed or an unverified one.
    if status == LoginStatus::Success {
        match session {
            Some((name, true)) => {
                let _ = writeln!(
                    output,
                    "   To read the signed-in page, call `fetch` with session \"{name}\"."
                );
            }
            Some((name, false)) => {
                let _ = writeln!(
                    output,
                    "   The session \"{name}\" was not saved to disk; `fetch` in this server can \
                 still use it while it stays in memory."
                );
            }
            None => output.push_str(
                "   No `session` was named, so this login is not kept: pass `session` to `login`, \
             then `fetch` with the same `session`, to read the page.\n",
            ),
        }
    }

    let status = status.as_str();
    let structured = crate::structured::build_structured([
        ("url", serde_json::Value::String(url.to_owned())),
        (
            "final_url",
            serde_json::Value::String(result.final_url.clone()),
        ),
        ("status", serde_json::Value::String(status.to_owned())),
        ("message", serde_json::Value::String(result.message.clone())),
        (
            "session",
            session.map_or(serde_json::Value::Null, |(name, _)| {
                serde_json::Value::String(name.to_owned())
            }),
        ),
        (
            "session_saved",
            serde_json::Value::Bool(session.is_some_and(|(_, saved)| saved)),
        ),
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

    use super::{
        ElicitResultAction, Redactor, Secret, confirm_text, label_text, oauth_result,
        redacted_report, safe_final_url,
    };

    const OAUTH_URL: &str = "https://accounts.example.com/oauth/authorize?client_id=x";

    fn structured_of(call: &rust_mcp_sdk::schema::CallToolResult) -> serde_json::Value {
        let structured = call
            .structured_content
            .clone()
            .expect("the OAuth branch returns structured content");
        serde_json::Value::Object(structured)
    }

    /// MIK-11326.OAUTH.1, .2, .3: the browser was only opened, so the result
    /// has the password branch's shape and says the login is not verified.
    #[test]
    fn an_opened_browser_is_an_unverified_login_with_the_full_shape() {
        let call = oauth_result(
            OAUTH_URL,
            Some("work"),
            ElicitResultAction::Accept,
            String::new(),
        )
        .expect("report builds");
        let structured = structured_of(&call);
        for key in [
            "url",
            "final_url",
            "status",
            "message",
            "session",
            "session_saved",
        ] {
            assert!(structured.get(key).is_some(), "missing {key}: {structured}");
        }
        assert_eq!(structured["status"], "unverified");
        assert_eq!(structured["session_saved"], false);
        assert_eq!(structured["session"], "work");
        assert_eq!(structured["url"], OAUTH_URL);
        let text = serde_json::to_string(&call.content).expect("content serialises");
        assert!(text.contains("Not verified"), "{text}");
        assert!(text.contains("not a confirmed login"), "{text}");
        for claim in ["finished", "completed", "successful", "fetch", "session"] {
            assert!(
                !text.contains(claim),
                "{claim:?} in an unverified result: {text}"
            );
        }
    }

    #[test]
    fn a_declined_or_cancelled_oauth_prompt_is_a_failed_login() {
        for action in [ElicitResultAction::Decline, ElicitResultAction::Cancel] {
            let call = oauth_result(OAUTH_URL, None, action, String::new()).expect("report builds");
            let structured = structured_of(&call);
            assert_eq!(structured["status"], "failed");
            assert_eq!(structured["session_saved"], false);
            assert_eq!(structured["session"], serde_json::Value::Null);
            let text = serde_json::to_string(&call.content).expect("content serialises");
            assert!(
                text.contains("Not logged in: OAuth flow cancelled by user"),
                "{text}"
            );
            assert!(!text.contains("fetch"), "{text}");
        }
    }

    /// MIK-11326.OAUTH.5: when redaction would change the url, none is shown.
    #[test]
    fn a_url_the_redaction_would_change_is_returned_empty() {
        let secret = Secret::Entered {
            username: "ann".to_owned(),
            password: zeroize::Zeroizing::new("hunter2".to_owned()),
        };
        let result = nab::LoginResult {
            success: false,
            final_url: String::new(),
            body: String::new(),
            message: "no".to_owned(),
        };
        let call = redacted_report(
            "https://example.com/login?echo=hunter2",
            &result,
            "",
            None,
            &Redactor::for_secret(&secret),
        )
        .expect("report builds");
        assert_eq!(structured_of_report(&call)["url"], "");
        let clean = redacted_report(
            "https://example.com/login",
            &result,
            "",
            None,
            &Redactor::for_secret(&secret),
        )
        .expect("report builds");
        assert_eq!(
            structured_of_report(&clean)["url"],
            "https://example.com/login"
        );
    }

    fn structured_of_report(call: &rust_mcp_sdk::schema::CallToolResult) -> serde_json::Value {
        structured_of(call)
    }

    /// MIK-11326.OAUTH.6: the hint to read the page comes after a login that
    /// worked, not after a failed one; `session_saved` does not depend on it.
    #[test]
    fn the_fetch_hint_follows_a_successful_login_only() {
        let report = |success| {
            let result = nab::LoginResult {
                success,
                final_url: "https://example.com/home".to_owned(),
                body: String::new(),
                message: "m".to_owned(),
            };
            redacted_report(
                "https://example.com/login",
                &result,
                "",
                Some(("work", true)),
                &Redactor(Vec::new()),
            )
            .expect("report builds")
        };
        let text = |call: &rust_mcp_sdk::schema::CallToolResult| {
            serde_json::to_string(&call.content).expect("content serialises")
        };
        let worked = report(true);
        let failed = report(false);
        assert!(text(&worked).contains("call `fetch` with session"));
        assert!(!text(&failed).contains("call `fetch`"), "{}", text(&failed));
        assert_eq!(structured_of(&failed)["session_saved"], true);

        // A failed login with a named session that was not saved: no advice
        // about reading a page, and `session_saved` says it was not saved.
        let unsaved = redacted_report(
            "https://example.com/login",
            &nab::LoginResult {
                success: false,
                final_url: String::new(),
                body: String::new(),
                message: "no".to_owned(),
            },
            "",
            Some(("work", false)),
            &Redactor(Vec::new()),
        )
        .expect("report builds");
        assert!(!text(&unsaved).contains("fetch"), "{}", text(&unsaved));
        assert_eq!(structured_of(&unsaved)["session_saved"], false);
        assert_eq!(structured_of(&unsaved)["session"], "work");
    }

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
            None,
            &Redactor(Vec::new()),
        )
        .expect("report builds");
        let text = serde_json::to_string(&call.content).expect("content serialises");
        (text, call.structured_content.expect("structured content"))
    }

    #[test]
    fn the_result_carries_only_what_nab_builds_never_the_page() {
        let result = nab::LoginResult {
            success: true,
            final_url: "https://example.com/home".to_owned(),
            body: "<p>Wrong password hunter2 and a secret in base64: aHVudGVyMg==</p>".to_owned(),
            message: "logged in".to_owned(),
        };
        let call = redacted_report(
            "https://example.com/login",
            &result,
            "",
            Some(("work", true)),
            &Redactor(Vec::new()),
        )
        .expect("report builds");
        let text = serde_json::to_string(&call.content).expect("content serialises");
        let structured = call.structured_content.expect("structured content");
        for shown in [
            text,
            serde_json::to_string(&structured).expect("structured"),
        ] {
            assert!(!shown.contains("hunter2"), "{shown}");
            assert!(!shown.contains("aHVudGVyMg"), "{shown}");
        }
        assert!(!structured.contains_key("content"), "no page content key");
        assert_eq!(structured["session"], "work");
        assert_eq!(structured["session_saved"], true);
    }

    #[test]
    fn the_final_url_is_the_origin_and_stays_on_the_login_host() {
        let login = "https://example.com/login";
        assert_eq!(
            safe_final_url(login, "https://u:pw@example.com/home/CODE?x=hunter2#frag"),
            "https://example.com"
        );
        assert_eq!(safe_final_url(login, "https://evil.test/home?x=1"), "");
        // A non-default port stays in the origin.
        assert_eq!(
            safe_final_url(
                "https://example.com:8443/login",
                "https://example.com:8443/a/b?c=d"
            ),
            "https://example.com:8443"
        );
        assert_eq!(safe_final_url(login, "not a url"), "");
        assert_eq!(safe_final_url("not a url", "https://example.com/"), "");
    }

    #[test]
    fn a_password_that_is_part_of_the_host_does_not_rewrite_the_final_url() {
        let secret = Secret::Entered {
            username: "ann".to_owned(),
            password: zeroize::Zeroizing::new("example".to_owned()),
        };
        let result = nab::LoginResult {
            success: true,
            final_url: "https://example.com/home".to_owned(),
            body: String::new(),
            message: "ok".to_owned(),
        };
        let call = redacted_report(
            "https://example.com/login",
            &result,
            "",
            None,
            &Redactor::for_secret(&secret),
        )
        .expect("report builds");
        let structured = call.structured_content.expect("structured content");
        assert_eq!(structured["final_url"], "", "no rewritten host");
        assert_eq!(structured["status"], "success");
    }

    #[test]
    fn the_result_says_how_to_read_the_page() {
        let result = nab::LoginResult {
            success: true,
            final_url: "https://example.com/home".to_owned(),
            body: String::new(),
            message: String::new(),
        };
        let say = |session| {
            let call = redacted_report(
                "https://example.com/login",
                &result,
                "",
                session,
                &Redactor(Vec::new()),
            )
            .expect("report builds");
            serde_json::to_string(&call.content).expect("content serialises")
        };
        assert!(say(Some(("work", true))).contains("call `fetch` with session"));
        assert!(say(Some(("work", false))).contains("was not saved"));
        assert!(say(None).contains("No `session` was named"));
    }

    /// A loopback listener and the "METHOD /path" lines it saw, once idle.
    async fn record_requests() -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/login", listener.local_addr().unwrap());
        let seen = tokio::spawn(async move {
            let mut seen = Vec::new();
            let wait = std::time::Duration::from_millis(500);
            while let Ok(Ok((mut socket, _))) = tokio::time::timeout(wait, listener.accept()).await
            {
                let mut head = [0_u8; 256];
                let n = socket.read(&mut head).await.unwrap_or(0);
                let line = String::from_utf8_lossy(&head[..n]);
                seen.push(line.lines().next().unwrap_or_default().to_owned());
            }
            seen
        });
        (url, seen)
    }

    /// MIK-11287: the login tool refuses an address the other tools refuse,
    /// with their error, before any request: a loopback login page, and an
    /// OAuth URL (checked before the OAuth branch) whose host does not
    /// resolve.
    #[tokio::test]
    async fn mik11287_the_login_tool_refuses_a_loopback_url_before_any_request() {
        let (url, seen) = record_requests().await;
        let oauth = "https://mik11287-nonexistent.github.com/login/oauth/authorize".to_owned();
        assert!(crate::elicitation::is_oauth_redirect(&oauth));

        for url in [url, oauth] {
            let tool = super::LoginTool {
                url: url.clone(),
                cookies: None,
                session: None,
            };

            let error = tool.run(None).await.expect_err("refused");

            let expected = crate::helpers::validate_tool_url(&url).expect_err("denied");
            assert_eq!(error.to_string(), expected.to_string(), "{url}");
        }
        assert_eq!(seen.await.unwrap(), Vec::<String>::new());
    }

    /// MIK-11287: a login without a named session still approves every hop
    /// under the SSRF policy, here the first GET; the redirect hops go
    /// through the same step (see the lib test of a denied redirect).
    #[tokio::test]
    async fn mik11287_a_login_without_a_session_approves_every_hop() {
        // The hop guard reads the env opt-outs; with one set, loopback may be
        // allowed on purpose, so the claim does not hold. There is no env
        // lock in this crate, and clearing a variable while other tests run
        // is unsound, so the test stands down instead.
        if [nab::ALLOW_PRIVATE_ENV, nab::ALLOWLIST_ENV]
            .iter()
            .any(|name| std::env::var_os(name).is_some())
        {
            // `eprintln!` is banned by clippy.toml; a failed write is ignored.
            use std::io::Write as _;
            let set: Vec<&str> = [nab::ALLOW_PRIVATE_ENV, nab::ALLOWLIST_ENV]
                .into_iter()
                .filter(|name| std::env::var_os(name).is_some())
                .collect();
            let _ = writeln!(
                std::io::stderr(),
                "SKIPPED mik11287 test: SSRF opt-out env set: {}",
                set.join(", ")
            );
            return;
        }
        let (url, seen) = record_requests().await;
        let mut note = String::new();
        let (client, _entry) = super::login_client(None, &url, &mut note)
            .await
            .expect("client");

        let result = nab::login::login_with_password(client, &url, "me", "hunter2", None).await;

        assert_eq!(seen.await.unwrap(), Vec::<String>::new());
        let message = result.expect_err("loopback is refused").to_string();
        assert!(message.contains("SSRF blocked"), "{message}");
    }

    /// A login through a named session and a later `fetch` with the same
    /// name resolve one session-store entry, so the cookies the login set
    /// are the ones the fetch sends: `session_login_client` (login) and
    /// `resolve_session` (fetch) both go to `get_or_create(name, ..)` on the
    /// process-wide store.
    #[tokio::test]
    async fn a_fetch_after_a_login_sees_the_login_session() {
        use crate::tools::client::{resolve_session, session_login_client};
        let name = "mik11321-login-then-fetch";
        let url = "https://shop.example/login";
        let mut note = String::new();
        let (_client, login_entry) = session_login_client(name, url, &mut note)
            .await
            .expect("the login's session");
        let page = reqwest::Url::parse(url).expect("url");
        login_entry
            .jar()
            .lock()
            .expect("jar")
            .parse("sid=abc123; Path=/; Secure", &page)
            .expect("a cookie the login set");

        let fetch_entry = resolve_session(name, None, "https://shop.example/account")
            .await
            .expect("the fetch's session");
        let jar = fetch_entry.jar().lock().expect("jar");
        let sid = jar
            .get("shop.example", "/", "sid")
            .expect("the session cookie");
        assert_eq!(sid.value(), "abc123");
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
        // The site echoes it into the final URL and the message: plain,
        // form-encoded, percent-encoded (either case of the hex digits) and
        // HTML-escaped.
        let result = nab::LoginResult {
            success: false,
            final_url: "https://example.com/login?password=p%40ss+w%26rd%2F1\
                        &b=p%40ss%20w%26rd%2F1&c=p%40ss%20w%26rd%2f1"
                .to_owned(),
            body: String::new(),
            message: format!("the site said {password} / p@ss w&amp;rd/1"),
        };
        let call = redacted_report(
            "https://example.com/login",
            &result,
            &format!("typed {password}\n"),
            None,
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
                    body: String::new(),
                    message: "the account page says abc".to_owned(),
                };
                let call = redacted_report("https://example.com/login", &result, "", None, &redact)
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
