//! `submit` tool — HTML form extraction and submission with CSRF handling.

use std::fmt::Write as FmtWrite;

use nab::session::SessionEntry;
use nab::{AcceleratedClient, SafeFetchResponse, SafeRequestOptions};
use rust_mcp_sdk::macros::{JsonSchema, mcp_tool};
use rust_mcp_sdk::schema::{CallToolResult, TextContent, schema_utils::CallToolError};
use serde::{Deserialize, Serialize};

use crate::helpers::{convert_body_async, resolve_cookie_header, validate_tool_url};
use crate::structured::{TOOL_TRUNCATION_LIMIT, truncate_markdown};
use crate::tools::client::{build_transient_session, persist_session, resolve_session};

// ─── Tool definition ─────────────────────────────────────────────────────────

#[mcp_tool(
    name = "submit",
    description = "Submit a web form with smart field extraction.

Fetches a page, parses all forms, extracts hidden fields and CSRF tokens,
merges user-provided fields, and submits via POST.

Use for: login forms, search forms, API interactions behind HTML pages.

Returns: Response body (markdown-converted) after form submission.",
    read_only_hint = false,
    open_world_hint = true
)]
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct SubmitTool {
    url: String,
    fields: Vec<String>,
    #[serde(default)]
    csrf_selector: Option<String>,
    /// Browser cookie source.
    ///
    /// Omit or use `"auto"` to seed from the default browser for this domain.
    /// Use `"none"` to disable cookie seeding, or pass an explicit browser name
    /// such as `"brave"`, `"chrome"`, `"firefox"`, `"safari"`, or `"edge"`.
    #[serde(default)]
    cookies: Option<String>,
    /// Named session for cookie persistence.  When set, the form page fetch
    /// and the POST submission both use the session's cookie jar, preserving
    /// authentication state. Session jars are AES-256-GCM encrypted at rest in
    /// `~/.nab/sessions/` on non-Windows platforms. See `fetch` `session` for
    /// full documentation.
    #[serde(default)]
    session: Option<String>,
}

impl SubmitTool {
    pub async fn run(&self) -> Result<CallToolResult, CallToolError> {
        let mut output = format!("📝 Submitting form on: {}\n", self.url);

        // The session's client (named, else transient). The session entry is
        // held until the session is saved below.
        let (page_html, client, _session) = self.fetch_page(&mut output).await?;

        let mut forms = nab::Form::parse_all(&page_html)
            .map_err(|e| CallToolError::from_message(e.to_string()))?;

        if forms.is_empty() {
            return Err(CallToolError::from_message("No forms found on page"));
        }

        let mut form = forms.remove(0);
        let _ = writeln!(output, "   Form: {} {}", form.method, form.action);

        if let Some(ref selector) = self.csrf_selector
            && let Ok(Some(token)) = nab::Form::extract_csrf_token(&page_html, selector)
        {
            let field_name = if selector.contains("name=") {
                selector
                    .split("name=")
                    .nth(1)
                    .and_then(|s| s.split(']').next())
                    .unwrap_or("csrf_token")
            } else {
                "csrf_token"
            };
            form.fields.insert(field_name.to_string(), token);
            output.push_str("   CSRF: extracted\n");
        }

        let user_fields = nab::parse_field_args(&self.fields)
            .map_err(|e| CallToolError::from_message(e.to_string()))?;
        form.merge_fields(&user_fields);

        let action_url = form
            .resolve_action(&self.url)
            .map_err(|e| CallToolError::from_message(e.to_string()))?;
        validate_tool_url(&action_url)?;
        let form_data = form.encode_urlencoded();

        let content_type = reqwest::header::HeaderValue::from_str(form.content_type())
            .map_err(|e| CallToolError::from_message(e.to_string()))?;
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::CONTENT_TYPE, content_type);
        let response = send_checked(
            &client,
            &action_url,
            SafeRequestOptions {
                method: reqwest::Method::POST,
                headers,
                body: Some(form_data.into()),
                ..SafeRequestOptions::default()
            },
        )
        .await?;

        let status = response.status;
        let body_bytes = response.body;
        if let Some(ref session_name) = self.session {
            persist_session(session_name).await?;
        }

        let _ = writeln!(output, "   Status: {status}\n");

        let conversion = convert_body_async(&body_bytes, "text/html", &action_url).await?;

        Ok(submit_result(
            output,
            status.as_u16(),
            &self.url,
            &conversion.markdown,
            &conversion.notices,
        ))
    }

    /// Fetch the form page and return `(html, client, session)`.
    ///
    /// Uses the named session when one is set, otherwise a transient unsaved
    /// one, so cookies and `Set-Cookie` state persist across the initial page
    /// fetch and the eventual form submit. The session's entry is returned to
    /// hold until the session is saved, so it cannot be evicted first.
    async fn fetch_page(
        &self,
        output: &mut String,
    ) -> Result<(String, AcceleratedClient, SessionEntry), CallToolError> {
        validate_tool_url(&self.url)?;
        let cookie_header = resolve_cookie_header(&self.url, self.cookies.as_deref());
        let session = if let Some(ref session_name) = self.session {
            let session = resolve_session(session_name, Some(&cookie_header), &self.url).await?;
            let _ = writeln!(output, "   Session: {session_name}");
            session
        } else {
            build_transient_session(Some(&cookie_header), &self.url)?
        };
        let client = AcceleratedClient::from_session(&session)
            .map_err(|e| CallToolError::from_message(e.to_string()))?;
        let page = send_checked(&client, &self.url, SafeRequestOptions::default()).await?;
        Ok((page.text_lossy(), client, session))
    }
}

/// The tool's result for a form reply: the page as text after what is already
/// in `output`, and the structured result (`url`, `status`, `content`, and
/// `screen_notices` when the conversion made notes about the page). The notes
/// are never part of the text or of `content`.
fn submit_result(
    mut output: String,
    status: u16,
    url: &str,
    markdown: &str,
    notices: &[String],
) -> CallToolResult {
    output.push_str(&truncate_markdown(markdown, TOOL_TRUNCATION_LIMIT));

    let mut structured = crate::structured::build_structured([
        ("url", serde_json::Value::String(url.to_owned())),
        ("status", serde_json::json!(status)),
        (
            "content",
            serde_json::Value::String(truncate_markdown(markdown, TOOL_TRUNCATION_LIMIT)),
        ),
    ]);
    crate::structured::insert_screen_notices(&mut structured, notices);
    let mut result = CallToolResult::text_content(vec![TextContent::from(output)]);
    result.structured_content = Some(structured);
    result
}

/// Send on a session's client through `request_safe`: every hop, the first
/// included, is approved under the env SSRF policy (the policy session
/// requests have always used) and connects to the approved address
/// (MIK-11286). The caller has already given the URL the tools' deny-all
/// check.
async fn send_checked(
    client: &AcceleratedClient,
    url: &str,
    options: SafeRequestOptions,
) -> Result<SafeFetchResponse, CallToolError> {
    let options = SafeRequestOptions {
        ssrf_policy: nab::SsrfPolicy::from_env(),
        // The form page is parsed as HTML: never ask for markdown.
        config: nab::SafeFetchConfig {
            prefer_markdown: false,
            ..nab::SafeFetchConfig::default()
        },
        ..options
    };
    client
        .request_safe(url, options)
        .await
        .map_err(|e| CallToolError::from_message(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::{convert_body_async, submit_result};

    const LOOKALIKE_REPLY: &str = r#"<html><body><p>Thanks, the form was sent. We will reply soon.</p><a href="http://xn--pple-43d.com/login">Sign in</a></body></html>"#;
    const CLEAN_REPLY: &str = r#"<html><body><p>Thanks, the form was sent.</p><a href="https://docs.invalid/a">Docs</a></body></html>"#;

    /// A form reply converted as the tool converts it, then built into the
    /// tool's result: the real router, no network.
    async fn result_for(reply: &'static str) -> rust_mcp_sdk::schema::CallToolResult {
        let body = bytes::Bytes::from_static(reply.as_bytes());
        let conversion = convert_body_async(&body, "text/html", "https://forms.invalid/post")
            .await
            .expect("the reply converts");
        submit_result(
            "sent\n".to_owned(),
            200,
            "https://forms.invalid/form",
            &conversion.markdown,
            &conversion.notices,
        )
    }

    /// MIK-11459.NDC.1: a form reply that links to a lookalike host says so in
    /// the structured result, under the key the fetch tool uses, and the notice
    /// is neither in the text nor in `content`.
    #[tokio::test]
    async fn a_form_reply_with_a_lookalike_link_reports_it_in_screen_notices() {
        let result = result_for(LOOKALIKE_REPLY).await;
        let structured = result.structured_content.as_ref().expect("structured");
        let notices = structured
            .get("screen_notices")
            .and_then(|value| value.as_array())
            .expect("screen_notices");
        assert_eq!(notices.len(), 1, "{structured:?}");
        assert!(
            notices[0].as_str().is_some_and(|n| n.contains("apple.com")),
            "{notices:?}"
        );
        let content = structured["content"].as_str().expect("content");
        assert!(!content.contains("written to look like"), "{content}");
        let shown = serde_json::to_value(&result).expect("result as json")["content"][0]["text"]
            .as_str()
            .expect("text block")
            .to_owned();
        assert!(!shown.contains("written to look like"), "{shown}");
    }

    /// A reply with nothing to say has no `screen_notices` key (a guard).
    #[tokio::test]
    async fn a_clean_form_reply_has_no_screen_notices() {
        let result = result_for(CLEAN_REPLY).await;
        let structured = result.structured_content.as_ref().expect("structured");
        assert!(!structured.contains_key("screen_notices"), "{structured:?}");
    }

    /// The structured result, with and without notices, conforms to the
    /// output schema `tools/list` advertises for the tool.
    #[tokio::test]
    async fn the_structured_result_conforms_to_the_advertised_schema() {
        for reply in [LOOKALIKE_REPLY, CLEAN_REPLY] {
            let result = result_for(reply).await;
            let structured = result.structured_content.as_ref().expect("structured");
            if let Err(why) = crate::tests::conforms_to_advertised_schema("submit", structured) {
                panic!("{why}");
            }
        }
    }

    /// A notice reaches the client as one clean line, whatever a producer wrote.
    #[test]
    fn a_notice_with_control_characters_is_one_clean_line() {
        let result = submit_result(
            String::new(),
            200,
            "https://forms.invalid/form",
            "page",
            &["first\nsecond\u{1b}[31m \u{202E}third".to_owned()],
        );
        let structured = result.structured_content.as_ref().expect("structured");
        let notices = structured
            .get("screen_notices")
            .and_then(|value| value.as_array())
            .expect("screen_notices");
        assert_eq!(notices[0], "first second[31m third", "{notices:?}");
    }
}
