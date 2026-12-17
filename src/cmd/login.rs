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
    let report = login_report(
        &result,
        cfg.save_session
            .then_some(|| login_flow.save_session(&cfg.url, cfg.save_session)),
    )?;
    for line in report.notes {
        diag!("{line}");
    }
    for line in report.lines {
        outln!("{line}");
    }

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

/// What a finished login says: `lines` for stdout, `notes` for stderr.
#[derive(Debug)]
struct LoginReport {
    lines: Vec<String>,
    notes: Vec<String>,
}

/// Runs the save step, then says what a finished login says, in order. A
/// rejected login fails first: `save` is not run and no success line is
/// produced for it. Saving a session stores nothing yet, so the report never
/// says one was saved: it says on stderr that nothing was.
fn login_report(
    result: &nab::LoginResult,
    save: Option<impl FnOnce() -> Result<()>>,
) -> Result<LoginReport> {
    ensure_login_succeeded(result)?;
    let mut notes = Vec::new();
    if let Some(save) = save {
        save()?;
        notes.push(
            "--save-session: saving a session is not implemented yet; no session was saved"
                .to_owned(),
        );
    }
    let lines = vec![
        "\n✅ Login successful!".to_owned(),
        format!("   Final URL: {}", result.final_url),
    ];
    Ok(LoginReport { lines, notes })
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

    /// MIK-11450.UPB.6 (PR 582): a failed result prints no success line and
    /// saves no session; an accepted one saves, then reports.
    #[test]
    fn a_failed_login_saves_no_session_and_reports_no_success() {
        let saved = std::cell::Cell::new(false);
        let save = || {
            saved.set(true);
            Ok(())
        };
        let error = login_report(&result(false, "Login rejected"), Some(save))
            .expect_err("a rejected login must fail");
        assert!(error.to_string().contains("Login rejected"), "{error}");
        assert!(!saved.get(), "no session is saved for a failed login");

        let report = login_report(&result(true, "Authenticated"), Some(save)).expect("accepted");
        assert!(saved.get());
        let success = [
            "\n✅ Login successful!",
            "   Final URL: https://site.example/home",
        ];
        assert_eq!(report.lines, success);

        // Without --save-session nothing is saved and no note appears.
        let none: Option<fn() -> Result<()>> = None;
        let report = login_report(&result(true, "Authenticated"), none).expect("accepted");
        assert_eq!(report.lines, success);
        assert!(report.notes.is_empty(), "{:?}", report.notes);

        // A save that fails fails the command: no success report follows it.
        let failing = || -> Result<()> { anyhow::bail!("disk full") };
        let error = login_report(&result(true, "Authenticated"), Some(failing))
            .expect_err("a failed save must fail");
        assert!(error.to_string().contains("disk full"), "{error}");
    }

    /// MIK-11455: saving a session is not implemented (`LoginFlow::save_session`
    /// stores nothing), so the command must never claim a saved session.
    #[test]
    fn a_login_never_claims_a_saved_session_while_saving_stores_nothing() {
        let stub = || Ok(());
        let report = login_report(&result(true, "Authenticated"), Some(stub)).expect("accepted");
        assert!(
            !report
                .lines
                .iter()
                .any(|line| line.contains("Session saved")),
            "{:?}",
            report.lines
        );
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("not implemented")),
            "{:?}",
            report.notes
        );
    }
}
