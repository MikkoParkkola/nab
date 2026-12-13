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

pub async fn cmd_login(cfg: &LoginConfig) -> Result<()> {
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
    if cfg.save_session {
        login_flow.save_session(&cfg.url, cfg.save_session)?;
        outln!("✅ Session saved");
    }

    outln!("\n✅ Login successful!");
    outln!("   Final URL: {}", result.final_url);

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

    output_body(&conversion.markdown, None, false, 0)?;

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

/// Whether the login flow stopped because 1Password has no login saved for
/// exactly this host, so a login for a parent domain is worth asking about.
fn needs_parent_login(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.to_string() == "No credentials found in 1Password for this URL")
}

/// Create HTTP client with cookie support and return cookie header.
fn create_login_client(cookies: &str, url: &str) -> Result<(AcceleratedClient, Option<String>)> {
    let client = AcceleratedClient::new()?;

    let domain = super::extract_domain(url);

    let header = super::resolve_cookie_header(cookies, &domain);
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
    use super::needs_parent_login;

    #[test]
    fn only_the_missing_credentials_error_asks_about_a_parent_login() {
        // MIK-11345 round 1: a parent-domain login is asked about only when the
        // flow reached the step that needs a credential and had none.
        let missing = anyhow::anyhow!("No credentials found in 1Password for this URL");
        assert!(needs_parent_login(&missing));
        let wrapped = missing.context("login failed");
        assert!(needs_parent_login(&wrapped));
        for other in [
            "Failed to fetch the login page",
            "1Password authentication required but not enabled",
            "No login form found",
        ] {
            assert!(!needs_parent_login(&anyhow::anyhow!(other)), "{other}");
        }
    }
}
