// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use reqwest::Method;

use super::fetch::build_client;
use super::output::{output_response, say};
use crate::OutputFormat;

/// All parameters for a `nab submit` invocation.
pub struct SubmitConfig {
    pub url: String,
    pub field_args: Vec<String>,
    pub csrf_from: Option<String>,
    pub show_headers: bool,
    pub format: OutputFormat,
    /// The browser whose cookies go to the form's own origin: a name, `auto`
    /// (the default browser) or `none`, as for `nab fetch`.
    pub cookies: String,
}

/// One request of the submit through the checked chain: the form page and the
/// submit are two requests of one visit, so both share `carry`, and the chain
/// judges every cookie at every hop (SSRF policy, five redirects, 10 MiB).
async fn send(
    client: &nab::AcceleratedClient,
    url: &str,
    method: Method,
    body: Option<(String, String)>,
    browser: Option<&str>,
    carry: &mut nab::CookieCarry,
) -> Result<nab::SafeFetchResponse> {
    let mut headers = client.profile().await.to_headers();
    if let Some((content_type, _)) = &body {
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_str(content_type)?,
        );
    }
    let options = nab::SafeRequestOptions {
        method,
        headers,
        body: body.map(|(_, fields)| bytes::Bytes::from(fields)),
        // A form page is read as the HTML it is.
        config: nab::SafeFetchConfig {
            prefer_markdown: false,
            ..nab::SafeFetchConfig::default()
        },
        ssrf_policy: nab::SsrfPolicy::from_env(),
    };
    client
        .request_safe_with_cookie_carry(url, options, browser, carry)
        .await
}

/// `text` with every spelling of a GET form's request URL, of its encoded
/// fields and of each field value (four characters or more, raw and encoded)
/// replaced by `shown`: the chain's errors name the request URL, which holds
/// the fields, hidden ones included.
fn without_fields(text: &str, request_url: &str, fields: &str, shown: &str) -> String {
    let normalized = url::Url::parse(request_url).ok().map(String::from);
    let mut secrets: Vec<String> = [Some(request_url), normalized.as_deref(), Some(fields)]
        .into_iter()
        .flatten()
        .map(str::to_owned)
        .collect();
    for (_, value) in url::form_urlencoded::parse(fields.as_bytes()) {
        if value.chars().count() >= 4 {
            secrets.push(url::form_urlencoded::byte_serialize(value.as_bytes()).collect());
            secrets.push(value.into_owned());
        }
    }
    // The longest first: a field value inside the URL must not leave its frame.
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    let mut out = text.to_owned();
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        out = out.replace(secret.as_str(), shown);
    }
    out
}

/// The form page, read through a fresh carry, and what the submit may carry on:
/// the carry and the browser whose cookies it may use. The form page and the
/// submit share one carry (see `request_safe_with_cookie_carry`). A page cut at
/// the download cap, or a partial reply, may lack its form or its fields: it is
/// refused before anything is submitted. A page that landed on another site
/// hands the submit nothing: no browser cookie, and none of that site's own.
async fn fetch_form_page(
    client: &nab::AcceleratedClient,
    cfg: &SubmitConfig,
) -> Result<(nab::SafeFetchResponse, nab::CookieCarry, Option<String>)> {
    let browser = super::resolve_browser_name(&cfg.cookies);
    let asked_origin = url::Url::parse(&cfg.url)?.origin();
    let mut carry = nab::CookieCarry::default();
    let page = send(
        client,
        &cfg.url,
        Method::GET,
        None,
        browser.as_deref(),
        &mut carry,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e:#}"))?;
    if let Some(note) = page.cap_note() {
        anyhow::bail!("the form page is incomplete ({note}); nothing was submitted");
    }
    if page.url.origin() == asked_origin {
        return Ok((page, carry, browser));
    }
    diag!("the form page moved to another site; no cookies are carried into the submit");
    Ok((page, nab::CookieCarry::default(), None))
}

/// Sends the filled form to its action through the carry. The error names the
/// action, not the request URL: a GET form's fields, hidden values included, are
/// in that URL, and the chain's messages print it. A GET failure says only its
/// root cause, with the fields scrubbed too.
async fn submit_form(
    client: &nab::AcceleratedClient,
    form: &nab::Form,
    action_url: &str,
    shown_action: &str,
    browser: Option<&str>,
    carry: &mut nab::CookieCarry,
) -> Result<nab::SafeFetchResponse> {
    let form_data = form.encode_urlencoded();
    let is_get = form.method.as_str() == "GET";
    let (request_url, method, body) = if is_get {
        // A GET form's fields are the query, set through the URL type so an
        // action with a fragment still carries them.
        let mut target = url::Url::parse(action_url)?;
        let query = match target.query() {
            Some(existing) if !existing.is_empty() => format!("{existing}&{form_data}"),
            _ => form_data.clone(),
        };
        target.set_query(Some(&query));
        (target.to_string(), Method::GET, None)
    } else {
        (
            action_url.to_owned(),
            Method::POST,
            Some((form.content_type().to_owned(), form_data.clone())),
        )
    };
    send(client, &request_url, method, body, browser, carry)
        .await
        .map_err(|e| {
            let text = if is_get {
                without_fields(
                    &e.root_cause().to_string(),
                    &request_url,
                    &form_data,
                    shown_action,
                )
            } else {
                format!("{e:#}")
            };
            // A POST that fails after it was sent may still have taken effect.
            let hint = if is_get || text.contains("denied") {
                ""
            } else {
                " The server may have received the form; check before sending it again."
            };
            anyhow::anyhow!("submitting to {shown_action} failed: {text}.{hint}")
        })
}

pub async fn cmd_submit(cfg: &SubmitConfig) -> Result<()> {
    use nab::{Form, parse_field_args};

    let started = Instant::now();
    // Every connection and redirect hop of this client is guarded, the form
    // page's and the submit's; both URLs are refused up front with `nab
    // fetch`'s message (MIK-11358), on the blocking pool because the check may
    // look a name up (MIK-11415). The opt-out is the environment's.
    let client = Arc::new(build_client(
        false,
        None,
        false,
        &nab::SsrfPolicy::from_env(),
    )?);
    super::first_url::check_first_url(&client, &cfg.url).await?;

    say(cfg.format, &format!("Fetching form page: {}", cfg.url));
    let (page, mut carry, browser) = fetch_form_page(&client, cfg).await?;
    let page_html = page.text_lossy();
    let mut forms = Form::parse_all(&page_html)?;

    if forms.is_empty() {
        anyhow::bail!("No forms found on page");
    }

    let mut form = forms.remove(0);
    // The form's method and action are the page's text: screened as printed.
    let found = nab::security::guard_server_url(
        &format!("{} {}", form.method, form.action),
        "cli_submit_form",
    )?;
    say(cfg.format, &format!("Found form: {found}"));
    say(
        cfg.format,
        &format!("  Hidden fields: {}", form.hidden_fields.len()),
    );

    if let Some(selector) = &cfg.csrf_from {
        if let Some(token) = Form::extract_csrf_token(&page_html, selector)? {
            // The token is a secret the page chose: its presence is said, no
            // part of it is printed.
            say(cfg.format, "  CSRF token extracted");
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
        } else {
            anyhow::bail!("CSRF token not found with selector: {selector}");
        }
    }

    let user_fields = parse_field_args(&cfg.field_args)?;
    say(cfg.format, &format!("  User fields: {}", user_fields.len()));
    form.merge_fields(&user_fields);

    // The page's own text decides where the form goes: a relative action is
    // read against the page that was reached, as a browser does.
    let action_url = form.resolve_action(page.url.as_str())?;
    // The form's action comes from the page: refuse it here, before any POST.
    super::first_url::check_first_url(&client, &action_url).await?;
    // The action as the page gave it, screened: what every output may name. A
    // GET form's fields go into the request URL, hidden ones included, so no
    // output names that URL.
    let shown_action = nab::security::guard_server_url(&action_url, "cli_submit_destination")?;
    say(cfg.format, &format!("Submitting to: {shown_action}"));

    let response = submit_form(
        &client,
        &form,
        &action_url,
        &shown_action,
        browser.as_deref(),
        &mut carry,
    )
    .await?;

    output_response(
        &response,
        &shown_action,
        cfg.show_headers,
        cfg.format,
        started,
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(url: String) -> SubmitConfig {
        SubmitConfig {
            url,
            field_args: Vec::new(),
            csrf_from: None,
            show_headers: false,
            format: OutputFormat::Full,
            cookies: "none".to_owned(),
        }
    }

    #[tokio::test]
    async fn a_form_page_on_loopback_is_refused_and_never_reached() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let error = cmd_submit(&config(format!("http://{addr}/form")))
            .await
            .expect_err("a loopback form page is refused");
        assert!(format!("{error:#}").contains("denied range"), "{error:#}");
        let reached =
            tokio::time::timeout(std::time::Duration::from_millis(300), listener.accept()).await;
        assert!(reached.is_err(), "the target was reached");
    }

    #[tokio::test]
    async fn a_form_page_on_the_metadata_address_is_refused() {
        let error = cmd_submit(&config("http://169.254.169.254/latest/".to_owned()))
            .await
            .expect_err("the metadata address is refused");
        assert!(format!("{error:#}").contains("denied range"), "{error:#}");
    }
}
