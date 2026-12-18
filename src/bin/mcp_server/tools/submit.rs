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
        let download_note = response.cap_note();
        let declared_type = response.content_type;
        let body_bytes = response.body;
        if let Some(ref session_name) = self.session {
            persist_session(session_name).await?;
        }

        let _ = writeln!(output, "   Status: {status}\n");

        // The server has answered: say so, so a failed reading is not taken for
        // a failed submission and repeated.
        let conversion = convert_reply(&declared_type, &body_bytes, &action_url)
            .await
            .map_err(|e| {
                CallToolError::from_message(format!(
                    "the server answered {status} (the submission reached it); \
                     its reply could not be read: {e}"
                ))
            })?;

        Ok(submit_result(
            output,
            status.as_u16(),
            &self.url,
            &conversion.markdown,
            &conversion.notices,
            download_note.as_deref(),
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
        Ok((whole_page_text(&page)?, client, session))
    }
}

/// The form page as text, or an error when the download of it is incomplete:
/// a form cut at the size cap (or a partial answer) may lack fields or a CSRF
/// token, and submitting what is left would send a different form.
fn whole_page_text(page: &SafeFetchResponse) -> Result<String, CallToolError> {
    match page.cap_note() {
        Some(note) => Err(CallToolError::from_message(format!(
            "nothing was submitted: the form page is incomplete. {note}"
        ))),
        None => Ok(page.text_lossy()),
    }
}

/// The tool's result for a form reply: the page as text after what is already
/// in `output`, and the structured result (`url`, `status`, `content`,
/// `screen_notices` when the conversion made notes about the page, and
/// `download_note` when the reply is incomplete). The notes are never part of
/// the text or of `content`; a `download_note` is also a text item of its own,
/// so a client that shows only text still sees that the reply was cut.
fn submit_result(
    mut output: String,
    status: u16,
    url: &str,
    markdown: &str,
    notices: &[String],
    download_note: Option<&str>,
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
    let mut items = vec![TextContent::from(output)];
    if let Some(note) = download_note {
        structured.insert("download_note".to_owned(), serde_json::json!(note));
        items.push(TextContent::from(format!("⚠️ {note}")));
    }
    let mut result = CallToolResult::text_content(items);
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

/// A form reply as the router converts it: by the Content-Type the server
/// declared, as the fetch tool reads a page (MIK-11473).
async fn convert_reply(
    declared_type: &str,
    body: &bytes::Bytes,
    action_url: &str,
) -> Result<nab::content::ConversionResult, CallToolError> {
    convert_body_async(body, declared_type, action_url).await
}

#[cfg(test)]
mod tests {
    use super::{convert_body_async, convert_reply, submit_result, whole_page_text};

    /// A form page as the client returns it; `truncated` says the download
    /// stopped at the size cap.
    fn page(html: &'static str, truncated: bool) -> nab::SafeFetchResponse {
        nab::SafeFetchResponse {
            status: reqwest::StatusCode::OK,
            version: reqwest::Version::HTTP_11,
            url: url::Url::parse("https://forms.invalid/form").expect("url"),
            content_type: "text/html".to_owned(),
            headers: Vec::new(),
            body: bytes::Bytes::from_static(html.as_bytes()),
            truncated,
            redirect_count: 0,
        }
    }

    /// MIK-11469: a reply cut at the download cap says so in the structured
    /// result (`download_note`) and in a text item of its own; the page text and
    /// `content` stay free of it.
    #[test]
    fn a_cut_reply_carries_its_note_in_the_structured_result_and_one_text_item() {
        let note = nab::http_client::truncation_note(10);
        let result = submit_result(
            "sent\n".to_owned(),
            200,
            "https://forms.invalid/form",
            "page",
            &[],
            Some(&note),
        );
        let structured = result.structured_content.as_ref().expect("structured");
        assert_eq!(structured["download_note"], note.as_str(), "{structured:?}");
        assert!(
            !structured["content"]
                .as_str()
                .expect("content")
                .contains("TRUNCATED")
        );
        let shown = serde_json::to_value(&result).expect("result as json");
        let items = shown["content"].as_array().expect("content items");
        assert_eq!(items.len(), 2, "{items:?}");
        assert!(
            !items[0]["text"]
                .as_str()
                .expect("text")
                .contains("TRUNCATED")
        );
        assert!(items[1]["text"].as_str().expect("note").contains(&note));
    }

    /// A whole reply has no `download_note` and one text item (a guard).
    #[test]
    fn a_whole_reply_has_no_download_note() {
        let result = submit_result(
            String::new(),
            200,
            "https://forms.invalid/form",
            "page",
            &[],
            None,
        );
        let structured = result.structured_content.as_ref().expect("structured");
        assert!(!structured.contains_key("download_note"), "{structured:?}");
        assert_eq!(result.content.len(), 1);
    }

    /// MIK-11469: a form page cut at the cap is refused, so no form is
    /// submitted from a page that may lack fields or a token; a whole page is
    /// read as before.
    #[test]
    fn a_form_page_cut_at_the_cap_is_refused() {
        let cut = whole_page_text(&page("<form>", true)).expect_err("a cut page is refused");
        let said = cut.to_string();
        assert!(
            said.contains("nothing was submitted") && said.contains("TRUNCATED"),
            "{said}"
        );
        let whole = whole_page_text(&page("<form></form>", false)).expect("a whole page reads");
        assert_eq!(whole, "<form></form>");
    }

    /// MIK-11473: the reply is read by the type the server declared, as the
    /// fetch tool reads a page. A JSON or plain-text reply keeps its layout and
    /// its angle brackets; a declared type is read with parameters and capitals;
    /// a headerless fragment keeps its tags (as `nab fetch` shows such a body);
    /// a page is still a page.
    #[tokio::test]
    async fn a_reply_is_read_by_the_type_it_declares() {
        let url = "https://forms.invalid/post";
        let json = bytes::Bytes::from_static(b"{\"a\": 1,\n  \"b\": \"x <i>y</i> z\"\n}\n");
        let said = convert_reply("application/json", &json, url)
            .await
            .expect("json converts")
            .markdown;
        assert!(
            said.contains("{\"a\": 1,\n  \"b\": \"x <i>y</i> z\"\n}"),
            "{said:?}"
        );

        let text = bytes::Bytes::from_static(b"line one\n  indented two\nline <b>three</b>\n");
        let said = convert_reply("text/plain", &text, url)
            .await
            .expect("text converts")
            .markdown;
        assert!(
            said.contains("line one\n  indented two\nline <b>three</b>"),
            "{said:?}"
        );

        let cased = bytes::Bytes::from_static(b"{\"k\":\n  \"v <u>w</u>\"}\n");
        let said = convert_reply("Application/JSON; charset=utf-8", &cased, url)
            .await
            .expect("cased type converts")
            .markdown;
        assert!(said.contains("{\"k\":\n  \"v <u>w</u>\"}"), "{said:?}");

        let fragment = bytes::Bytes::from_static(b"<p>Saved</p>");
        let said = convert_reply("", &fragment, url)
            .await
            .expect("fragment converts")
            .markdown;
        assert!(said.contains("<p>Saved</p>"), "{said:?}");

        // The same fragment under a declared HTML type is a page: this fails if
        // the declared type is dropped on the way to the router.
        let said = convert_reply("Text/HTML; charset=utf-8", &fragment, url)
            .await
            .expect("declared fragment converts")
            .markdown;
        assert!(said.contains("Saved") && !said.contains("<p>"), "{said:?}");

        let page = bytes::Bytes::from_static(CLEAN_REPLY.as_bytes());
        let said = convert_reply("text/html; charset=utf-8", &page, url)
            .await
            .expect("page converts")
            .markdown;
        assert!(
            said.contains("the form was sent") && !said.contains("<p>"),
            "{said:?}"
        );
    }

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
            None,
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

    /// A notice reaches the client as one clean line, whatever a producer wrote.
    #[test]
    fn a_notice_with_control_characters_is_one_clean_line() {
        let result = submit_result(
            String::new(),
            200,
            "https://forms.invalid/form",
            "page",
            &["first\nsecond\u{1b}[31m \u{202E}third".to_owned()],
            None,
        );
        let structured = result.structured_content.as_ref().expect("structured");
        let notices = structured
            .get("screen_notices")
            .and_then(|value| value.as_array())
            .expect("screen_notices");
        assert_eq!(notices[0], "first second[31m third", "{notices:?}");
    }
}
