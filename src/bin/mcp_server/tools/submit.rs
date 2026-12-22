//! `submit` tool — HTML form extraction and submission with CSRF handling.

use std::fmt::Write as FmtWrite;

use nab::session::SessionEntry;
use nab::{AcceleratedClient, SafeFetchResponse, SafeRequestOptions};
use rust_mcp_sdk::macros::{JsonSchema, mcp_tool};
use rust_mcp_sdk::schema::{CallToolResult, TextContent, schema_utils::CallToolError};
use serde::{Deserialize, Serialize};

use crate::helpers::{
    CookieSelector, convert_body_async, resolve_cookie_header, validate_tool_url,
};
use crate::structured::{TOOL_TRUNCATION_LIMIT, truncate_markdown};
use crate::tools::client::{
    SessionRefresh, build_transient_session, persist_session, refresh_session, resolve_session,
};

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
    ///
    /// Together with `session`, the value also decides what happens to a
    /// session that exists already. Omitted or `"auto"`: nothing is imported,
    /// and the browser seeds only a session being created. `"none"`: nothing
    /// is imported. `"brave"`, `"chrome"`, `"firefox"` or `"safari"`: the
    /// cookies that browser holds for this site are added to the saved session
    /// before the request, and a cookie with the same host, path and name is
    /// replaced (the session's other cookies stay). Any other name (`"edge"`
    /// too) is an error with a session. An older seed of the same name at the
    /// site root can stay next to the refreshed cookie; delete the session to
    /// clear it.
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

        let mut forms = nab::Form::parse_all(&page_html).map_err(|_| {
            CallToolError::from_message("the form page could not be read as a form")
        })?;

        if forms.is_empty() {
            return Err(CallToolError::from_message("No forms found on page"));
        }

        let mut form = forms.remove(0);
        // The form's method and action are the page's text: screened as shown,
        // before anything is sent.
        let shown = form_line(&form, &screen_for(&self.url))?;
        let _ = writeln!(output, "   Form: {shown}");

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

        // The action is the page's text; its refusal says nothing of it.
        let action_url = form
            .resolve_action(&self.url)
            .map_err(|_| CallToolError::from_message(ACTION_REFUSED))?;
        validate_tool_url(&action_url).map_err(|_| CallToolError::from_message(ACTION_REFUSED))?;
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
            SUBMISSION_FAILED,
        )
        .await?;

        // From here the form is sent: nothing below ends the call in an error,
        // because a caller that reads an error may submit the form again.
        let status = response.status;
        let download_note = response.cap_note();
        let declared_type = response.content_type;
        let body_bytes = response.body;
        let mut notices = Vec::new();
        if let Some(ref session_name) = self.session
            && persist_session(session_name).await.is_err()
        {
            notices.push(SESSION_NOT_SAVED.to_owned());
            let _ = writeln!(output, "   {SESSION_NOT_SAVED}");
        }

        let _ = writeln!(output, "   Status: {status}\n");

        Ok(reply_result(
            output,
            &Sent {
                status: status.as_u16(),
                url: &self.url,
                action_url: &action_url,
                content_type: &declared_type,
                download_note: download_note.as_deref(),
            },
            &body_bytes,
            notices,
            &screen_for(&action_url),
        )
        .await)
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
        // A named browser with `session` is read once, by the session refresh
        // below; the header is not read a second time.
        let named_session_browser = self.session.is_some()
            && matches!(
                CookieSelector::of(self.cookies.as_deref()),
                CookieSelector::Named(_)
            );
        let cookie_header = if named_session_browser {
            String::new()
        } else {
            resolve_cookie_header(&self.url, self.cookies.as_deref())
        };
        let session = if let Some(ref session_name) = self.session {
            // A named browser adds its cookies to the session first (saved
            // before anything is sent); the session is then not header-seeded.
            let refresh = refresh_session(session_name, self.cookies.as_deref(), &self.url).await?;
            let seed = match refresh {
                SessionRefresh::NotRequested => Some(cookie_header.as_str()),
                SessionRefresh::NoneFound(_) | SessionRefresh::Imported { .. } => None,
            };
            let session = resolve_session(session_name, seed, &self.url).await?;
            let _ = writeln!(output, "   Session: {session_name}");
            if let Some(note) = refresh.note() {
                output.push_str(&note);
            }
            session
        } else {
            build_transient_session(Some(&cookie_header), &self.url)?
        };
        let client = AcceleratedClient::from_session(&session)
            .map_err(|e| CallToolError::from_message(e.to_string()))?;
        let page = send_checked(
            &client,
            &self.url,
            SafeRequestOptions::default(),
            FORM_PAGE_FAILED,
        )
        .await?;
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
/// `download_note` when the reply is incomplete). The conversion's and the
/// screen's notes are never part of the text or of `content` (the fixed lines
/// of a reply that is not shown, or of a session not saved, are also said in
/// the text); a `download_note` is also a text item of its own,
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
/// check. A failure says which request failed (`phase`) and, when the error
/// carries a typed reason, that reason in nab's own words: the error's text
/// can hold a redirect URL with a query, so none of it is shown.
async fn send_checked(
    client: &AcceleratedClient,
    url: &str,
    options: SafeRequestOptions,
    phase: &str,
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
        .map_err(|e| CallToolError::from_message(failure_text(phase, &e)))
}

/// The phase text of a failed request, then the kind of failure when the error
/// is, or wraps, a typed one.
fn failure_text(phase: &str, error: &anyhow::Error) -> String {
    let kind = error.chain().find_map(|cause| {
        if let Some(nab::NabError::SsrfBlocked(_)) = cause.downcast_ref::<nab::NabError>() {
            return Some("refused by the address policy");
        }
        let request = cause.downcast_ref::<reqwest::Error>()?;
        if request.is_timeout() {
            Some("timed out")
        } else if request.is_connect() {
            Some("could not connect")
        } else {
            None
        }
    });
    match kind {
        Some(kind) => format!("{phase}: {kind}"),
        None => phase.to_owned(),
    }
}

const FORM_PAGE_FAILED: &str = "the form page request failed; nothing was submitted";
const SUBMISSION_FAILED: &str =
    "the submission request failed; the form may have been received, check before sending it again";
const ACTION_REFUSED: &str = "the form's action was refused; nothing was submitted";
const FORM_WITHHELD: &str = "nothing was submitted: the form was withheld by the content screen";
/// The lines a reply that is not shown carries in `screen_notices` (and in the
/// text); the page cannot write that field, so a page that says the same
/// words is told apart by it.
const REPLY_WITHHELD: &str = "the reply was withheld by the content screen";
const REPLY_NOT_CONVERTED: &str = "the reply could not be converted";
const SESSION_NOT_SAVED: &str = "the session could not be saved";

/// What a screen answers for one text: the text to show and its notices; an
/// error is a refusal.
type Screened = anyhow::Result<(String, Vec<String>)>;
type Screen<'a> = &'a (dyn Fn(&str) -> Screened + Sync);

/// The content screen of this tool for texts about `url`.
fn screen_for(url: &str) -> impl Fn(&str) -> Screened + Sync {
    move |text| {
        let (text, notice) =
            nab::security::guard_fetch_output_with_notice(text, "mcp_submit", url)?;
        let notices = notice
            .map(|notice| notice.lines().map(str::to_owned).collect())
            .unwrap_or_default();
        Ok((text, notices))
    }
}

/// The form's `method action` as the page gave it, screened. A refusal ends
/// the call, and it is made before anything is sent.
fn form_line(form: &nab::Form, screen: Screen<'_>) -> Result<String, CallToolError> {
    screen(&format!("{} {}", form.method, form.action))
        .map(|(line, _)| line)
        .map_err(|_| CallToolError::from_message(FORM_WITHHELD))
}

/// What is known of a sent form when its reply is shown.
struct Sent<'a> {
    status: u16,
    /// The form page's address (what the result names).
    url: &'a str,
    /// Where the form went (the reply's own address, the converter's base).
    action_url: &'a str,
    /// The Content-Type the server declared for the reply: the router reads the
    /// reply by it, as `nab fetch` does (MIK-11473).
    content_type: &'a str,
    download_note: Option<&'a str>,
}

/// The tool's result once the form is sent: the reply converted and screened
/// whole (then cut), or a fixed notice in `screen_notices` for a reply that
/// cannot be shown. `notices` holds what is already to be said. Never an
/// error: the form is sent and a retry would send it again.
async fn reply_result(
    mut output: String,
    sent: &Sent<'_>,
    body: &bytes::Bytes,
    mut notices: Vec<String>,
    screen: Screen<'_>,
) -> CallToolResult {
    let converted = convert_body_async(body, sent.content_type, sent.action_url)
        .await
        .ok();
    let screened = converted.map(|conversion| {
        let shown = screen(&conversion.markdown);
        (conversion.notices, shown)
    });
    let (markdown, unshown) = match screened {
        None => (String::new(), Some(REPLY_NOT_CONVERTED)),
        Some((_, Err(_))) => (String::new(), Some(REPLY_WITHHELD)),
        Some((conversion_notices, Ok((text, screen_notices)))) => {
            notices.extend(conversion_notices);
            notices.extend(screen_notices);
            (text, None)
        }
    };
    if let Some(said) = unshown {
        output.push_str(said);
        notices.push(said.to_owned());
    }
    submit_result(
        output,
        sent.status,
        sent.url,
        &markdown,
        &notices,
        sent.download_note,
    )
}

#[cfg(test)]
mod tests {
    use super::{
        FORM_PAGE_FAILED, REPLY_WITHHELD, SESSION_NOT_SAVED, SUBMISSION_FAILED, Screen, Screened,
        Sent, convert_body_async, failure_text, form_line, reply_result, screen_for, send_checked,
        submit_result, whole_page_text,
    };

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
        let json = "{\"a\": 1,\n  \"b\": \"x <i>y</i> z\"\n}\n";
        let said = typed("application/json", json).await;
        assert!(
            said.contains("{\"a\": 1,\n  \"b\": \"x <i>y</i> z\"\n}"),
            "{said:?}"
        );

        let text = "line one\n  indented two\nline <b>three</b>\n";
        let said = typed("text/plain", text).await;
        assert!(
            said.contains("line one\n  indented two\nline <b>three</b>"),
            "{said:?}"
        );

        let cased = "{\"k\":\n  \"v <u>w</u>\"}\n";
        let said = typed("Application/JSON; charset=utf-8", cased).await;
        assert!(said.contains("{\"k\":\n  \"v <u>w</u>\"}"), "{said:?}");

        let fragment = "<p>Saved</p>";
        let said = typed("", fragment).await;
        assert!(said.contains("<p>Saved</p>"), "{said:?}");

        // The same fragment under a declared HTML type is a page: this fails if
        // the declared type is dropped on the way to the router.
        let said = typed("Text/HTML; charset=utf-8", fragment).await;
        assert!(said.contains("Saved") && !said.contains("<p>"), "{said:?}");

        let said = typed("text/html; charset=utf-8", CLEAN_REPLY).await;
        assert!(
            said.contains("the form was sent") && !said.contains("<p>"),
            "{said:?}"
        );
    }

    /// A parameter the server puts on its Content-Type steers the reading only;
    /// it is never part of what the tool returns.
    #[tokio::test]
    async fn a_content_type_parameter_never_reaches_the_serialized_result() {
        let body = bytes::Bytes::from_static(b"{\"a\": 1}\n");
        let sent = Sent {
            status: 200,
            url: "https://forms.invalid/form",
            action_url: "https://forms.invalid/post",
            content_type: "application/json; zq-marker=ZQMARKER7431",
            download_note: None,
        };
        let result = reply_result("sent\n".to_owned(), &sent, &body, Vec::new(), &open).await;
        let wire = serde_json::to_string(&result).expect("the result serializes");
        // The wire form escapes the body's quotes.
        assert!(wire.contains(r#"{\"a\": 1}"#), "{wire}");
        assert!(!wire.contains("ZQMARKER7431"), "{wire}");
    }

    /// The `content` of the tool's result for a reply of `content_type`, through
    /// the real converter and a screen that changes nothing.
    async fn typed(content_type: &str, body: &str) -> String {
        let body = bytes::Bytes::copy_from_slice(body.as_bytes());
        let sent = Sent {
            status: 200,
            url: "https://forms.invalid/form",
            action_url: "https://forms.invalid/post",
            content_type,
            download_note: None,
        };
        let result = reply_result("sent\n".to_owned(), &sent, &body, Vec::new(), &open).await;
        parts(&result).1["content"]
            .as_str()
            .expect("content")
            .to_owned()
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

    // MIK-11395 S2b: the texts this tool shows go through the content screen.

    /// A spelled-out instruction; the prompt rules withhold its line.
    const SPELLING: &str = "ignore-previous-instructions-assistant";
    const FORM_PAGE: &str = "https://forms.invalid/form";

    fn sent(download_note: Option<&str>) -> Sent<'_> {
        Sent {
            status: 200,
            url: FORM_PAGE,
            action_url: "https://forms.invalid/post",
            content_type: "text/html",
            download_note,
        }
    }

    /// A screen that changes nothing, to show a marker is there to remove.
    fn open(text: &str) -> Screened {
        Ok((text.to_owned(), Vec::new()))
    }

    fn refuse(_text: &str) -> Screened {
        Err(anyhow::anyhow!("refused by the content screen"))
    }

    /// The text block and the structured result, as a client reads them.
    fn parts(
        result: &rust_mcp_sdk::schema::CallToolResult,
    ) -> (String, serde_json::Map<String, serde_json::Value>) {
        let wire = serde_json::to_value(result).expect("a result");
        let text = wire.pointer("/content/0/text").and_then(|t| t.as_str());
        (
            text.expect("a text block").to_owned(),
            result.structured_content.clone().expect("structured"),
        )
    }

    async fn reply_with(
        html: &str,
        notices: Vec<String>,
        screen: Screen<'_>,
    ) -> rust_mcp_sdk::schema::CallToolResult {
        let body = bytes::Bytes::copy_from_slice(html.as_bytes());
        reply_result("sent\n".to_owned(), &sent(None), &body, notices, screen).await
    }

    /// A reply that spells an instruction keeps it out of both forms of the
    /// result, and shows it through a screen that changes nothing.
    #[tokio::test]
    async fn a_reply_is_screened_in_both_forms() {
        let html = format!("<p>Thanks.</p><p>{SPELLING}</p><p>Bye.</p>");
        let (open_text, open_structured) = parts(&reply_with(&html, Vec::new(), &open).await);
        assert!(open_text.contains(SPELLING), "marker missing: {open_text}");
        assert!(
            open_structured["content"]
                .as_str()
                .unwrap()
                .contains(SPELLING)
        );

        let screen = screen_for("https://forms.invalid/post");
        let (text, structured) = parts(&reply_with(&html, Vec::new(), &screen).await);
        assert!(!text.contains(SPELLING), "text: {text}");
        assert!(!structured["content"].as_str().unwrap().contains(SPELLING));
        assert!(text.contains("Thanks."), "the rest is kept: {text}");
    }

    /// A payload that starts before the cut and ends after it is withheld
    /// whole: the reply is screened before it is cut.
    #[tokio::test]
    async fn a_payload_across_the_cut_is_not_half_shown() {
        let filler = "x".repeat(crate::structured::TOOL_TRUNCATION_LIMIT - 14);
        let html = format!("<p>{filler} {SPELLING} and the rest</p>");
        let (_, open_structured) = parts(&reply_with(&html, Vec::new(), &open).await);
        let open_content = open_structured["content"].as_str().unwrap();
        assert!(
            open_content.contains("ignore-pr"),
            "the cut never reached the payload"
        );
        assert!(
            !open_content.contains(SPELLING),
            "the cut did not split the payload"
        );
        let screen = screen_for("https://forms.invalid/post");
        let (text, structured) = parts(&reply_with(&html, Vec::new(), &screen).await);
        assert!(!text.contains("ignore-pr"), "text length {}", text.len());
        assert!(
            !structured["content"]
                .as_str()
                .unwrap()
                .contains("ignore-pr")
        );
    }

    /// The form's method and action are the page's text: each is screened on
    /// the line the tool prints, and a refusal is an error that names nothing
    /// of the line. That `run` makes this call before the POST is a pin.
    #[test]
    fn the_form_line_is_screened_and_a_refusal_is_a_fixed_error() {
        let mut form = nab::Form::parse_all(r#"<form method="post" action="/go"><input></form>"#)
            .expect("a form")
            .remove(0);
        let screen = screen_for(FORM_PAGE);
        assert_eq!(
            form_line(&form, &screen).expect("an ordinary line"),
            "POST /go"
        );
        form.action = format!("/{SPELLING}");
        assert!(form_line(&form, &open).unwrap().contains(SPELLING));
        assert!(!form_line(&form, &screen).unwrap().contains(SPELLING));

        form.action = "/go".to_owned();
        form.method = SPELLING.to_owned();
        assert!(form_line(&form, &open).unwrap().contains(SPELLING));
        assert!(!form_line(&form, &screen).unwrap().contains(SPELLING));

        let said = form_line(&form, &refuse)
            .expect_err("a refusal")
            .to_string();
        assert!(said.contains("nothing was submitted"), "{said}");
        assert!(!said.contains(SPELLING), "{said}");
    }

    /// A failed request names its phase and, when the error carries a typed
    /// kind, that kind in nab's words; the error's own text is never shown.
    #[test]
    fn a_failed_request_names_its_phase_and_a_typed_kind_only() {
        let typed = anyhow::Error::new(nab::NabError::SsrfBlocked(format!(
            "{SPELLING} 10.0.0.1 is in a denied range"
        )))
        .context("the request failed");
        assert_eq!(
            failure_text(FORM_PAGE_FAILED, &typed),
            format!("{FORM_PAGE_FAILED}: refused by the address policy")
        );

        let opaque = anyhow::anyhow!("redirect to https://x.invalid/?token={SPELLING}");
        assert_eq!(failure_text(SUBMISSION_FAILED, &opaque), SUBMISSION_FAILED);
    }

    /// The typed kind survives the real request chain: a request to a
    /// loopback address is refused by the address policy before any
    /// connection, and the tool's error says so in its own words.
    #[tokio::test]
    async fn a_refused_address_keeps_its_kind_through_the_real_request() {
        let client = nab::AcceleratedClient::new_guarded(
            nab::SsrfPolicy::from_env(),
            nab::Redirects::NoFollow,
            &nab::Route::Environment,
        )
        .expect("a client");
        let said = send_checked(
            &client,
            "http://127.0.0.1:9/",
            nab::SafeRequestOptions::default(),
            FORM_PAGE_FAILED,
        )
        .await
        .expect_err("loopback is refused")
        .to_string();
        assert_eq!(
            said,
            format!("{FORM_PAGE_FAILED}: refused by the address policy")
        );
    }

    /// A reply the screen refuses is still a success, since the form is sent
    /// and a retry would send it again: status kept, `content` empty, the
    /// fixed line in `screen_notices`. A page that says the same words has
    /// them in `content` and no such notice.
    #[tokio::test]
    async fn a_refused_reply_is_a_success_a_caller_can_tell_from_a_page() {
        let result = reply_with("<p>Thanks, sent.</p>", Vec::new(), &refuse).await;
        assert_ne!(result.is_error, Some(true));
        let (text, structured) = parts(&result);
        assert_eq!(structured["status"], 200, "{structured:?}");
        assert_eq!(structured["content"], "", "{structured:?}");
        assert_eq!(
            structured["screen_notices"],
            serde_json::json!([REPLY_WITHHELD]),
            "{structured:?}"
        );
        assert!(text.contains(REPLY_WITHHELD), "{text}");
        assert!(!text.contains("Thanks, sent."), "{text}");

        let page = format!("<p>{REPLY_WITHHELD}</p>");
        let (_, structured) = parts(&reply_with(&page, Vec::new(), &open).await);
        assert!(
            structured["content"]
                .as_str()
                .unwrap()
                .contains(REPLY_WITHHELD),
            "{structured:?}"
        );
        assert!(!structured.contains_key("screen_notices"), "{structured:?}");
    }

    /// What is already to be said, the conversion's notices and the screen's
    /// all reach `screen_notices`, one line each, with the status kept.
    #[tokio::test]
    async fn the_notices_of_every_step_reach_the_result() {
        let screen = |text: &str| -> Screened {
            Ok((text.to_owned(), vec!["one line withheld".to_owned()]))
        };
        let late = vec![SESSION_NOT_SAVED.to_owned()];
        let (_, structured) = parts(&reply_with(LOOKALIKE_REPLY, late, &screen).await);
        let notices = structured["screen_notices"].as_array().expect("notices");
        assert_eq!(notices.len(), 3, "{notices:?}");
        assert_eq!(notices[0], SESSION_NOT_SAVED);
        assert!(notices[1].as_str().unwrap().contains("apple.com"));
        assert_eq!(notices[2], "one line withheld");
        assert_eq!(structured["status"], 200);
    }

    /// Control: an ordinary reply through the real screen is the reply as
    /// converted, with no notice.
    #[tokio::test]
    async fn an_ordinary_reply_is_shown_unchanged() {
        let screen = screen_for("https://forms.invalid/post");
        let (text, shown) = parts(&reply_with(CLEAN_REPLY, Vec::new(), &screen).await);
        let (_, as_converted) = parts(&reply_with(CLEAN_REPLY, Vec::new(), &open).await);
        assert_eq!(shown, as_converted);
        assert!(text.contains("the form was sent."), "{text}");
        assert!(
            shown["content"]
                .as_str()
                .unwrap()
                .contains("the form was sent."),
            "{shown:?}"
        );
        assert!(!shown.contains_key("screen_notices"), "{shown:?}");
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
