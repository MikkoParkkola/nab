use std::time::Instant;

use anyhow::Result;

use super::fetch::build_client;
use super::output::output_response;
use crate::OutputFormat;

/// All parameters for a `nab submit` invocation.
pub struct SubmitConfig {
    pub url: String,
    pub field_args: Vec<String>,
    pub csrf_from: Option<String>,
    pub show_headers: bool,
    pub format: OutputFormat,
}

/// A progress line: on stdout in `full`, as before; on stderr in `compact` and
/// `json`, so stdout carries only the result, as `nab fetch` does.
fn say(format: OutputFormat, line: &str) {
    if matches!(format, OutputFormat::Full) {
        outln!("{line}");
    } else {
        diag!("{line}");
    }
}

pub async fn cmd_submit(cfg: &SubmitConfig) -> Result<()> {
    use nab::{Form, parse_field_args};

    let started = Instant::now();
    // Every connection and redirect hop of this client is guarded, the form
    // page's and the submit's; both URLs are refused up front with `nab
    // fetch`'s message (MIK-11358). The opt-out is the environment's.
    let client = build_client(false, None, false, &nab::SsrfPolicy::from_env())?;
    client.check_url(&cfg.url)?;

    say(cfg.format, &format!("Fetching form page: {}", cfg.url));
    let page_html = client
        .fetch_text(&cfg.url)
        .await
        .map_err(|e| anyhow::anyhow!("{e:#}"))?;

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

    let action_url = form.resolve_action(&cfg.url)?;
    // The form's action comes from the page: refuse it here, before any POST.
    client.check_url(&action_url)?;
    // The action as the page gave it, screened: what every output may name. A
    // GET form's fields go into the request URL, hidden ones included, so no
    // output names that URL.
    let shown_action = nab::security::guard_server_url(&action_url, "cli_submit_destination")?;
    say(cfg.format, &format!("Submitting to: {shown_action}"));

    let form_data = form.encode_urlencoded();
    let request = match form.method.as_str() {
        "GET" => {
            // For GET forms, append fields as query parameters
            let get_url = if action_url.contains('?') {
                format!("{action_url}&{form_data}")
            } else {
                format!("{action_url}?{form_data}")
            };
            client.inner().get(&get_url)
        }
        _ => client
            .inner()
            .post(&action_url)
            .header("Content-Type", form.content_type())
            .body(form_data),
    };
    // The error names the action, not the request URL: a GET form's fields,
    // hidden values included, are in that URL, and reqwest's error would print it.
    let response = request.send().await.map_err(|e| {
        anyhow::anyhow!(
            "submitting to {shown_action} failed: {:#}",
            anyhow::Error::from(e.without_url())
        )
    })?;

    output_response(
        response,
        &shown_action,
        cfg.show_headers,
        cfg.format,
        started,
    )
    .await?;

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
