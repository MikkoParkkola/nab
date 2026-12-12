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
    use nab::LoginFlow;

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

    let (client, cookie_header) = create_login_client(&cfg.cookies, &cfg.url)?;

    // A parent-domain login is used only after the user agrees here; an
    // exact-host login needs no question and the flow finds it itself.
    let saved = super::parent_login::choose(
        nab::OnePasswordAuth::new(None).get_all_logins_for_url(&cfg.url)?,
    )?;

    #[cfg(feature = "browser")]
    let login_flow = {
        let mut flow = LoginFlow::new(client, cfg.use_1password, cookie_header);
        if cfg.use_browser {
            flow = flow.with_browser(true);
        }
        flow
    };

    #[cfg(not(feature = "browser"))]
    let login_flow = LoginFlow::new(client, cfg.use_1password, cookie_header);

    let login_flow = match saved {
        Some(login) => login_flow.with_login(login),
        None => login_flow,
    };
    let result = login_flow.login(&cfg.url).await?;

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
