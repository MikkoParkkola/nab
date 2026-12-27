// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
use std::time::Instant;

use anyhow::Result;

use nab::AcceleratedClient;

use super::output::{compact_line, json_document, output_body, say, write_stdout_line};
use crate::OutputFormat;

/// All parameters for a `nab login` invocation.
#[allow(clippy::struct_excessive_bools)] // 1:1 map of CLI boolean flags
pub struct LoginConfig {
    pub url: String,
    pub use_1password: bool,
    pub cookies: String,
    pub format: OutputFormat,
    #[cfg(feature = "browser")]
    pub use_browser: bool,
}

/// Run the login. An error names the URLs it met as scheme, host and path only:
/// a site's redirect target can carry a session token in its query, and the
/// HTTP client puts the whole URL in its error text.
pub async fn cmd_login(cfg: &LoginConfig) -> Result<()> {
    login(cfg).await.map_err(|error| plain_error(&error))
}

/// `error` with the URLs in each layer's text cut to [`plain_urls`].
fn plain_error(error: &anyhow::Error) -> anyhow::Error {
    let mut layers: Vec<String> = error.chain().map(|e| plain_urls(&e.to_string())).collect();
    let mut plain = anyhow::anyhow!("{}", layers.pop().unwrap_or_default());
    while let Some(layer) = layers.pop() {
        plain = plain.context(layer);
    }
    plain
}

/// `url` without its userinfo, query and fragment.
fn plain_url(url: &str) -> String {
    if let Ok(mut parsed) = url::Url::parse(url) {
        parsed.set_query(None);
        parsed.set_fragment(None);
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        return parsed.to_string();
    }
    // Not a URL the parser takes: cut it by hand, user info included.
    let bare = url.split(['?', '#']).next().unwrap_or_default();
    let Some((scheme, rest)) = bare.split_once("://") else {
        return bare.to_owned();
    };
    let end = rest.find('/').unwrap_or(rest.len());
    let host = rest[..end].rsplit('@').next().unwrap_or_default();
    format!("{scheme}://{host}{}", &rest[end..])
}

/// `text` with each `http(s)://` URL in it cut to [`plain_url`]. A URL runs to
/// white space or one of `" < >`; the closing marks that a message wraps
/// around it (`)`, `]`, `}`, `'`, and the stops `. , ; : ! ?`) are not part of it.
fn plain_urls(text: &str) -> String {
    const WRAP: &[char] = &[')', ']', '}', '\'', '.', ',', ';', ':', '!', '?'];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    // ASCII lower case keeps every byte index, so a scheme in any case is found.
    while let Some(start) = ["http://", "https://"]
        .iter()
        .filter_map(|scheme| rest.to_ascii_lowercase().find(scheme))
        .min()
    {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '<' | '>'))
            .unwrap_or(tail.len());
        let url = tail[..end].trim_end_matches(WRAP);
        out.push_str(&plain_url(url));
        rest = &tail[url.len()..];
    }
    out.push_str(rest);
    out
}

async fn login(cfg: &LoginConfig) -> Result<()> {
    let started = Instant::now();
    // The browser login drives the caller's own Chrome, which a proxy variable
    // does not route.
    #[cfg(feature = "browser")]
    if cfg.use_browser {
        super::fetch::browser_guard(
            super::fetch::proxy_setting(None, false, super::fetch::proxy_env_var()).as_deref(),
        )?;
    }
    if !cfg.use_1password {
        anyhow::bail!("Login requires 1Password integration. Use --1password flag.");
    }

    if !nab::OnePasswordAuth::is_available() {
        anyhow::bail!(
            "1Password CLI not available. Install with: brew install 1password-cli\n\
             Then authenticate with: op account add"
        );
    }

    say(
        cfg.format,
        &format!("🔐 Starting auto-login for: {}", plain_url(&cfg.url)),
    );

    // The login flow uses a login saved for exactly this host on its own. A
    // parent-domain login is asked about only when the flow found nothing else
    // and needs a credential: a page that cookies already open, or one with no
    // login form, never asks.
    let (result, reply) = match attempt(cfg, None).await {
        Err(error) if needs_parent_login(&error) => {
            let logins = nab::OnePasswordAuth::new(None).get_all_logins_for_url(&cfg.url)?;
            match super::parent_login::choose(logins)? {
                Some(login) => attempt(cfg, Some(login)).await?,
                None => return Err(error),
            }
        }
        other => other?,
    };
    // A login the site rejected is a failed command: the message says why.
    for line in login_report(&result)? {
        say(cfg.format, &line);
    }

    print_page(cfg, &result, &reply, started)
}

/// One login attempt: a fresh client and flow, using `login` when the caller
/// has already got the user's agreement for it, else what the flow finds.
async fn attempt(
    cfg: &LoginConfig,
    login: Option<nab::auth::SavedLogin>,
) -> Result<(nab::LoginResult, nab::LoginResponse)> {
    let (client, cookie_header) = create_login_client(&cfg.cookies, &cfg.url, cfg.format)?;

    #[cfg(feature = "browser")]
    let flow = {
        let mut flow = nab::LoginFlow::new(client, cfg.use_1password, cookie_header);
        if cfg.use_browser {
            flow = flow.with_browser(true);
        }
        flow
    };

    #[cfg(not(feature = "browser"))]
    let flow = nab::LoginFlow::new(client, cfg.use_1password, cookie_header);

    let flow = match login {
        Some(login) => flow.with_login(login),
        None => flow,
    };
    flow.login_with_response(&cfg.url).await
}

/// The type a page's text is converted by: what the server declared, with the
/// first character deciding only when it declared none or a generic one.
fn conversion_type(declared: Option<&str>, body: &str) -> &'static str {
    let media = declared
        .and_then(|value| value.split(';').next())
        .map_or(String::new(), |value| value.trim().to_ascii_lowercase());
    if matches!(media.as_str(), "text/html" | "application/xhtml+xml") {
        "text/html"
    } else if media.is_empty() || media == "application/octet-stream" {
        if body.starts_with('<') {
            "text/html"
        } else {
            "text/plain"
        }
    } else {
        "text/plain"
    }
}

/// Print the page a login ended on in `cfg.format`: `full` the page under a
/// heading; `compact` the status line and then the page; `json` one object with
/// the keys of `nab fetch --format json`. In every format the page passes the
/// content screen (`json` also screens the declared type it prints), and the
/// URL is the one the user typed, cut to scheme, host and path.
fn print_page(
    cfg: &LoginConfig,
    result: &nab::LoginResult,
    reply: &nab::LoginResponse,
    started: Instant,
) -> Result<()> {
    let kind = conversion_type(reply.content_type.as_deref(), &result.body);
    let conversion = nab::content::ContentRouter::new().convert(result.body.as_bytes(), kind)?;
    if matches!(cfg.format, OutputFormat::Full) {
        outln!("\n📄 Final page content:");
    }
    // The page is the server's text, whatever the format (MIK-11395 F6: the
    // `full` format printed it with no screen).
    let typed = plain_url(&cfg.url);
    let (markdown, notice) =
        nab::security::guard_fetch_output_with_notice(&conversion.markdown, "cli_login", &typed)?;
    if let Some(notice) = notice {
        diag!("{notice}");
    }
    let status = reply.status.unwrap_or_default();
    match cfg.format {
        OutputFormat::Full => output_body(&markdown, None, None, 0, None)?,
        OutputFormat::Compact => {
            let line = compact_line(status, reply.body_bytes, started.elapsed());
            write_stdout_line(&line)?;
            output_body(&markdown, None, None, 0, None)?;
        }
        OutputFormat::Json => {
            let declared = reply.content_type.as_deref().unwrap_or_default();
            let declared = nab::security::guard_server_url(declared, "cli_login_header")?;
            let typed = nab::security::guard_server_url(&plain_url(&cfg.url), "cli_login")?;
            let document = json_document(&typed, status, &declared, &markdown, started.elapsed());
            write_stdout_line(&serde_json::to_string(&document)?)?;
        }
    }
    for line in super::notice_lines(&conversion.notices) {
        diag!("{line}");
    }
    Ok(())
}

/// What a finished login says, in order (the caller picks the stream). A rejected login fails
/// first: no success line is produced for it.
fn login_report(result: &nab::LoginResult) -> Result<Vec<String>> {
    ensure_login_succeeded(result)?;
    Ok(vec![
        "\n✅ Login successful!".to_owned(),
        format!("   Final URL: {}", plain_url(&result.final_url)),
    ])
}

/// Fails with the login's own message unless the site accepted the login.
fn ensure_login_succeeded(result: &nab::LoginResult) -> Result<()> {
    if result.success {
        return Ok(());
    }
    anyhow::bail!("{}", result.message)
}

/// Whether the login flow stopped because 1Password has no login saved for
/// exactly this host, so a login for a parent domain is worth asking about.
fn needs_parent_login(error: &anyhow::Error) -> bool {
    nab::login_needs_saved_login(error)
}

/// Create HTTP client with cookie support and return cookie header.
fn create_login_client(
    cookies: &str,
    url: &str,
    format: OutputFormat,
) -> Result<(AcceleratedClient, Option<String>)> {
    // Guarded (MIK-11358): connections and redirect hops, the credential POST
    // included, are vetted under the environment's SSRF policy.
    let client = AcceleratedClient::new_guarded(
        nab::SsrfPolicy::from_env(),
        nab::Redirects::Follow,
        &nab::Route::Environment,
    )?;

    let domain = super::extract_domain(url);

    let header = super::resolve_cookie_header(cookies, url);
    let cookie_header = if header.is_empty() {
        None
    } else {
        say(format, &format!("🍪 Loading cookies for {domain}"));
        Some(header)
    };

    Ok((client, cookie_header))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(success: bool, message: &str) -> nab::LoginResult {
        nab::LoginResult {
            success,
            final_url: "https://site.example/home".to_owned(),
            body: String::new(),
            message: message.to_owned(),
        }
    }

    /// MIK-11437 S4.1: the declared type decides how a page is converted; the
    /// first character decides only when the server declared none or a generic one.
    #[test]
    fn a_pages_declared_type_decides_how_it_is_converted() {
        for (declared, body, expected) in [
            (Some("text/html; charset=utf-8"), "x", "text/html"),
            (Some("application/xhtml+xml"), "x", "text/html"),
            (Some("text/plain"), "<p>no</p>", "text/plain"),
            (Some("application/json"), "<p>no</p>", "text/plain"),
            (Some("text/x-html-template"), "<p>no</p>", "text/plain"),
            (None, "<p>sniffed</p>", "text/html"),
            (Some(""), "plain words", "text/plain"),
            (
                Some("application/octet-stream"),
                "<p>sniffed</p>",
                "text/html",
            ),
        ] {
            assert_eq!(conversion_type(declared, body), expected, "{declared:?}");
        }
    }

    /// MIK-11414.REP.2: a rejected login fails the command with its message;
    /// an accepted one does not.
    #[test]
    fn a_rejected_login_fails_the_command_with_its_message() {
        let error = ensure_login_succeeded(&result(false, "Login rejected: the site answered 403"))
            .expect_err("a rejected login must fail");
        assert!(error.to_string().contains("answered 403"), "{error}");
        assert!(ensure_login_succeeded(&result(true, "Authenticated")).is_ok());
    }

    /// MIK-11437 S4.1a: a URL in the output is scheme, host and path only.
    #[test]
    fn urls_in_text_are_cut_to_scheme_host_and_path() {
        assert_eq!(
            plain_url("https://u:p@h.example/a/b?token=x#frag"),
            "https://h.example/a/b"
        );
        assert_eq!(
            plain_urls(
                "error sending request for url (http://h.example/p?token=x): refused, \
                 and https://i.example/q?a=1 too"
            ),
            "error sending request for url (http://h.example/p): refused, \
             and https://i.example/q too"
        );
        assert_eq!(plain_urls("no url in this text"), "no url in this text");
        // A mark in the path or the query is part of the URL; the marks a
        // message wraps around it are not. Nothing of the query stays but the
        // marks that end it.
        assert_eq!(
            plain_urls("failed for (http://h.example/a(b)/c?token=x&n=(1))."),
            "failed for (http://h.example/a(b)/c))."
        );
        assert_eq!(
            plain_urls("failed for 'http://h.example/it's?token=x'"),
            "failed for 'http://h.example/it's'"
        );
        // A URL the parser does not take loses its user info and query too.
        assert_eq!(plain_url("http://u:p@[bad/x?token=y"), "http://[bad/x");
        // A scheme in capitals is a scheme.
        assert_eq!(
            plain_urls("failed at HTTP://h.example/p?token=x"),
            "failed at http://h.example/p"
        );
    }

    /// A socket `BrokenPipe` is an ordinary failure now (MIK-11464): the cut
    /// error loses its token and is not a closed reader, so `run_cli` exits 1.
    #[test]
    fn a_socket_pipe_error_prints_without_its_query_and_fails() {
        let pipe = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        let shown = plain_error(&pipe.context("writing to http://h.example/x?token=z"));
        assert!(!format!("{shown:#}").contains("token"), "{shown:#}");
        assert!(!crate::cmd::output::is_closed_reader(&shown));
        let other = anyhow::anyhow!("error for url (http://h.example/p?token=x)")
            .context("login failed at http://h.example/q?token=y");
        let plain = plain_error(&other);
        assert_eq!(
            format!("{plain:#}"),
            "login failed at http://h.example/q: error for url (http://h.example/p)"
        );
    }

    /// MIK-11450.UPB.6 (PR 582): a failed result prints no success line; an
    /// accepted one reports its final URL.
    #[test]
    fn a_failed_login_reports_no_success() {
        let error =
            login_report(&result(false, "Login rejected")).expect_err("a rejected login must fail");
        assert!(error.to_string().contains("Login rejected"), "{error}");

        let lines = login_report(&result(true, "Authenticated")).expect("accepted");
        assert_eq!(
            lines,
            [
                "\n✅ Login successful!",
                "   Final URL: https://site.example/home",
            ]
        );
    }
}
