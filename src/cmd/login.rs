use anyhow::Result;

use nab::AcceleratedClient;

use super::output::output_body;
use crate::OutputFormat;

/// All parameters for a `nab login` invocation.
#[allow(clippy::struct_excessive_bools)] // 1:1 map of CLI boolean flags
pub struct LoginConfig {
    pub url: String,
    pub use_1password: bool,
    pub save_session: bool,
    pub cookies: String,
    pub format: OutputFormat,
    #[cfg(feature = "browser")]
    pub use_browser: bool,
}

/// Run the login. An error names the URLs it met as scheme, host and path only:
/// a site's redirect target can carry a session token in its query, and the
/// HTTP client puts the whole URL in its error text.
pub async fn cmd_login(cfg: &LoginConfig) -> Result<()> {
    login(cfg).await.map_err(|error| {
        let mut layers: Vec<String> = error.chain().map(|e| plain_urls(&e.to_string())).collect();
        let mut plain = anyhow::anyhow!("{}", layers.pop().unwrap_or_default());
        while let Some(layer) = layers.pop() {
            plain = plain.context(layer);
        }
        plain
    })
}

/// `url` without its userinfo, query and fragment.
fn plain_url(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut parsed) => {
            parsed.set_query(None);
            parsed.set_fragment(None);
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.to_string()
        }
        Err(_) => url.split(['?', '#']).next().unwrap_or_default().to_owned(),
    }
}

/// `text` with each `http(s)://` URL in it cut to [`plain_url`]: a URL ends at
/// white space or one of `) " ' < >`.
fn plain_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = ["http://", "https://"]
        .iter()
        .filter_map(|scheme| rest.find(scheme))
        .min()
    {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\'' | '<' | '>'))
            .unwrap_or(tail.len());
        out.push_str(&plain_url(&tail[..end]));
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

async fn login(cfg: &LoginConfig) -> Result<()> {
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

    outln!("🔐 Starting auto-login for: {}", cfg.url);

    // The login flow uses a login saved for exactly this host on its own. A
    // parent-domain login is asked about only when the flow found nothing else
    // and needs a credential: a page that cookies already open, or one with no
    // login form, never asks.
    let (login_flow, result) = match attempt(cfg, None).await {
        Err(error) if needs_parent_login(&error) => {
            let logins = nab::OnePasswordAuth::new(None).get_all_logins_for_url(&cfg.url)?;
            match super::parent_login::choose(logins)? {
                Some(login) => attempt(cfg, Some(login)).await?,
                None => return Err(error),
            }
        }
        other => other?,
    };
    // A login the site rejected is a failed command: the message says why, and
    // no session is saved for it.
    ensure_login_succeeded(&result)?;
    if cfg.save_session {
        login_flow.save_session(&cfg.url, cfg.save_session)?;
        outln!("✅ Session saved");
    }

    outln!("\n✅ Login successful!");
    outln!("   Final URL: {}", plain_url(&result.final_url));

    if matches!(cfg.format, OutputFormat::Full) {
        outln!("\n📄 Final page content:");
    }

    let router = nab::content::ContentRouter::new();
    let content_type = if result.body.starts_with('<') {
        "text/html"
    } else {
        "text/plain"
    };
    let conversion = router.convert(result.body.as_bytes(), content_type)?;

    output_body(&conversion.markdown, None, false, 0, None)?;

    Ok(())
}

/// One login attempt: a fresh client and flow, using `login` when the caller
/// has already got the user's agreement for it, else what the flow finds.
async fn attempt(
    cfg: &LoginConfig,
    login: Option<nab::auth::SavedLogin>,
) -> Result<(nab::LoginFlow, nab::LoginResult)> {
    let (client, cookie_header) = create_login_client(&cfg.cookies, &cfg.url)?;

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
    let result = flow.login(&cfg.url).await?;
    Ok((flow, result))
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
fn create_login_client(cookies: &str, url: &str) -> Result<(AcceleratedClient, Option<String>)> {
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
        outln!("🍪 Loading cookies for {domain}");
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
    }
}
