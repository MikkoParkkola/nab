// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! `nab fetch --1password`: the checks that run before anything is requested
//! (MIK-11489, first step), and the login they hand to the send.
//!
//! A flag that promises a login must not quietly give a fetch without one, so
//! every case in which a saved login cannot be used ends the command before
//! any request, naming the origin and the reason. When every rule holds, the
//! login goes to `fetch_1password_send`, which sends it only after the
//! origin's own Basic challenge.
//!
//! The rules that need only the command line run first, so a doomed request
//! never makes `op` ask for an unlock. The login is matched on its primary URL
//! alone, by scheme, host and port (the public lookup carries no more); an
//! item whose matching URL is not its primary one is refused. A failed `op`
//! call and a missing login cannot be told apart here, and the message says
//! both.

use anyhow::{Result, bail};
use url::Url;

use super::fetch::FetchConfig;
use super::fetch_1password_send::Login;

/// A saved login for the asked-for host, as the checks see it.
pub(super) struct Candidate {
    pub primary_url: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
}

/// Run the checks for `cfg`; on success the login to send.
pub(super) fn check(cfg: &FetchConfig) -> Result<Login> {
    decide(
        cfg,
        super::fetch::proxy_env_var(),
        nab::OnePasswordAuth::is_available,
        vault_candidates,
    )
}

/// The exact-host logins of the vault for `url`.
fn vault_candidates(url: &str) -> Result<Vec<Candidate>> {
    let saved = nab::OnePasswordAuth::new(None).get_all_logins_for_url(url)?;
    Ok(saved
        .iter()
        .filter(|entry| *entry.host_check() == nab::auth::HostCheck::Exact)
        .map(|entry| {
            let credential = entry.credential();
            Candidate {
                primary_url: credential.url.clone(),
                username: credential.username.clone(),
                password: credential.password.clone(),
            }
        })
        .collect())
}

fn decide(
    cfg: &FetchConfig,
    env_proxy: Option<&str>,
    available: impl FnOnce() -> bool,
    candidates: impl FnOnce(&str) -> Result<Vec<Candidate>>,
) -> Result<Login> {
    if let Some(reason) = local_refusal(cfg, env_proxy) {
        bail!("--1password: refused, {reason}");
    }
    // Past the local rules the URL is a parsed https URL.
    let Some(asked) = origin_of(&cfg.url, false) else {
        bail!("--1password: refused, the URL is not https (a saved login is sent only over https)");
    };
    if !available() {
        bail!("--1password: refused, 1Password is not available or not signed in");
    }
    // A failed lookup reads like no login: the two cannot be told apart.
    let found = candidates(&cfg.url).unwrap_or_default();
    let mut matching: Vec<Candidate> = found
        .into_iter()
        .filter(|c| {
            c.primary_url
                .as_deref()
                .and_then(|saved| origin_of(saved, true))
                .is_some_and(|saved| saved == asked)
        })
        .collect();
    let Some(login) = matching.pop() else {
        bail!(
            "--1password: refused, no saved login for this exact origin was found, or \
             1Password could not be read: {asked}"
        );
    };
    if !matching.is_empty() {
        bail!("--1password: refused, more than one login matches {asked}");
    }
    let (Some(username), Some(password)) = (login.username, login.password) else {
        bail!("--1password: refused, the matching login has no username or no password");
    };
    if !usable_field(&username, true) || !usable_field(&password, false) {
        bail!("--1password: refused, the login's username or password is not usable");
    }
    Ok(Login { username, password })
}

/// The first rule of the command line that rules a saved login out, if any.
/// The batch rule comes first: a batch carries no URL of its own.
fn local_refusal(cfg: &FetchConfig, env_proxy: Option<&str>) -> Option<&'static str> {
    if cfg.batch_file.is_some()
        || cfg.render
        || cfg.render_dom
        || cfg.interactive
        || cfg.warmup_url.is_some()
    {
        return Some(
            "--batch, --render, --render-dom, --interactive and --warmup-url do not work with \
             --1password",
        );
    }
    if cfg.pages.is_some() {
        return Some("--pages does not work with --1password");
    }
    // The automatic X Article route is a browser route; it is not supported here.
    if nab::url_class::is_x_article_url(&cfg.url) {
        return Some("--1password does not support X Article URLs in this version");
    }
    let parsed = Url::parse(&cfg.url).ok();
    if parsed.as_ref().is_none_or(|url| url.scheme() != "https") {
        return Some("the URL is not https (a saved login is sent only over https)");
    }
    if parsed
        .as_ref()
        .is_some_and(|url| !url.username().is_empty() || url.password().is_some())
    {
        return Some("the URL has user info");
    }
    if cfg.custom_headers.iter().any(|header| {
        let name = header.split(':').next().unwrap_or_default().trim();
        name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("host")
    }) {
        return Some("a typed Authorization or Host header cannot be combined with --1password");
    }
    if super::fetch::proxy_setting(cfg.proxy.as_deref(), cfg.tor, env_proxy).is_some() {
        return Some(
            "a proxy or Tor resolves the name itself; a saved login goes only on a direct \
             connection",
        );
    }
    // The spelling the request is made with: the request builder reads it as
    // written, so a lower-case name would be a different, extension method.
    // A POST that only `--data` implied is not a typed method: the `--data`
    // refusal below names the option the user passed.
    if super::fetch::typed_non_get_method(cfg) {
        return Some("only GET (in capitals) can carry a saved login");
    }
    // What follows would be ignored by the request that carries the login, so
    // it is refused here instead of being dropped without a word.
    if !cfg.custom_headers.is_empty() {
        return Some(
            "--add-header cannot be combined with --1password: that request carries no other headers",
        );
    }
    if cfg.auto_referer {
        return Some(
            "--auto-referer cannot be combined with --1password: that request carries no referer",
        );
    }
    if cfg.data.is_some() {
        return Some("--data cannot be combined with --1password: that request has no body");
    }
    if !matches!(cfg.cookies.as_str(), "auto" | "none") {
        return Some(
            "--cookies cannot be combined with --1password: that request carries no browser cookies",
        );
    }
    if cfg.links {
        return Some(
            "--links cannot be combined with --1password: the link list is rendered after the login is sent and cannot be checked for it",
        );
    }
    if cfg.show_headers {
        return Some(
            "--headers cannot be combined with --1password: response headers are not screened for the login",
        );
    }
    if cfg.capture_cookies {
        return Some(
            "--capture-cookies cannot be combined with --1password: response headers are not screened for the login",
        );
    }
    if cfg.show_diff {
        return Some(
            "--diff cannot be combined with --1password: a page fetched with a login is not kept for comparison",
        );
    }
    if !matches!(
        cfg.waf_mode,
        super::fetch::WafMode::Auto | super::fetch::WafMode::Off
    ) {
        return Some(
            "--waf-mode cannot be combined with --1password: no challenge solver runs on that request",
        );
    }
    if cfg.browser_cdp_url.is_some() {
        return Some("--browser-cdp-url cannot be combined with --1password: no browser is used");
    }
    None
}

/// The origin of a URL as the user reads it (`https://host`, a port only when
/// it is not the scheme's default), which is also what the messages name and
/// what two origins are compared by. The CLI's error screen writes a URL back
/// in this form, so building it here keeps the message and its source alike.
/// A saved URL may be a bare host (`example.com`, `host:8443`): with
/// `bare_is_https` it is read as https, by the lookup's own rule for what a
/// bare host is. A URL with no origin (an opaque one) has none.
fn origin_of(text: &str, bare_is_https: bool) -> Option<String> {
    let parse = |text: &str| Url::parse(text).ok().filter(Url::has_host);
    let url = parse(text).or_else(|| {
        (bare_is_https && is_bare_host(text))
            .then(|| parse(&format!("https://{text}")))
            .flatten()
    })?;
    let origin = url.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

/// `host` or `host:port` and nothing else; the host is dotted or `localhost`,
/// so a scheme such as `tel:1234` is never read as a host.
fn is_bare_host(text: &str) -> bool {
    let (host, port) = text.split_once(':').unwrap_or((text, "0"));
    (host.contains('.') || host.eq_ignore_ascii_case("localhost"))
        && !host.contains(['/', '?', '#', '@', '\\', ' '])
        && !port.is_empty()
        && port.bytes().all(|byte| byte.is_ascii_digit())
}

/// A value that can be put in a Basic credential: not empty, no control
/// character, and for the username no colon (the server would split there).
fn usable_field(value: &str, username: bool) -> bool {
    if value.is_empty() || value.chars().any(char::is_control) {
        return false;
    }
    !username || !value.contains(':')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OutputFormat;

    const URL: &str = "https://192.0.2.1/page";

    fn cfg() -> FetchConfig {
        FetchConfig::for_url(URL.to_owned(), OutputFormat::Full)
    }

    fn login(primary: &str) -> Candidate {
        Candidate {
            primary_url: Some(primary.to_owned()),
            username: Some("ada".to_owned()),
            password: Some("pw".to_owned()),
        }
    }

    /// The decision with `op` available and these logins found.
    fn decide_with(cfg: &FetchConfig, found: Vec<Candidate>) -> Result<Login> {
        decide(cfg, None, || true, |_| Ok(found))
    }

    /// The one case the command-line tests cannot reach: every rule holds, so
    /// the saved login is handed to the send. It cannot run through the CLI
    /// hermetically, because the hermetic site is reached through a proxy, and
    /// a proxy is refused; the send itself is tested over a local TLS origin.
    #[test]
    fn when_every_rule_holds_the_login_is_handed_to_the_send() {
        let login = decide_with(&cfg(), vec![login("https://192.0.2.1")]).unwrap();
        assert_eq!(
            (login.username.as_str(), login.password.as_str()),
            ("ada", "pw")
        );
    }

    #[test]
    fn an_origin_is_scheme_host_and_effective_port_whatever_the_spelling() {
        let origin = |text: &str| origin_of(text, false);
        let same = [
            ("https://EXAMPLE.test/a?b#c", "https://example.test"),
            ("https://example.test:443/", "https://example.test"),
            ("https://example.test", "https://example.test"),
            ("https://example.test:8443/", "https://example.test:8443"),
            ("https://b\u{fc}cher.test/", "https://xn--bcher-kva.test"),
            ("https://[::1]:8443/x", "https://[::1]:8443"),
            ("http://example.test", "http://example.test"),
        ];
        for (text, expected) in same {
            assert_eq!(origin(text).as_deref(), Some(expected), "{text}");
        }
        // A trailing dot is another name, so it is another origin (it fails closed).
        assert_ne!(
            origin("https://example.test./"),
            origin("https://example.test/")
        );
        // An opaque origin is no origin: two of them must never compare equal.
        assert_eq!(origin("file:///tmp/x"), None);
        assert_eq!(origin("data:text/plain,x"), None);
        // No host, no origin.
        assert_eq!(origin("mailto:ada@example.test"), None);
    }

    #[test]
    fn a_bare_host_as_the_saved_url_is_read_as_https() {
        assert!(decide_with(&cfg(), vec![login("192.0.2.1")]).is_ok());
        assert!(decide_with(&cfg(), vec![login("192.0.2.1:443")]).is_ok());
        assert!(decide_with(&cfg(), vec![login("192.0.2.1:8443")]).is_err());
        // Text that is not a bare host is never read as one.
        assert!(!is_bare_host("tel:1234"));
        assert!(!is_bare_host("192.0.2.1/path"));
        assert!(decide_with(&cfg(), vec![login("192.0.2.1/login")]).is_err());
    }

    #[test]
    fn a_local_refusal_asks_nothing_of_op() {
        let mut typed = cfg();
        typed.custom_headers = vec!["Authorization: Basic eDp5".to_owned()];
        let mut post = cfg();
        post.method = "POST".to_owned();
        let mut article = cfg();
        article.url = "https://x.com/i/article/123".to_owned();
        for refused in [typed, post, article] {
            let outcome = decide(
                &refused,
                None,
                || unreachable!("op was asked"),
                |_| unreachable!("op was asked"),
            );
            assert!(outcome.is_err());
        }
        let proxied = decide(
            &cfg(),
            Some("HTTPS_PROXY"),
            || unreachable!("op was asked"),
            |_| unreachable!("op was asked"),
        );
        assert!(proxied.is_err());
    }

    #[test]
    fn an_unavailable_op_is_refused_before_the_lookup() {
        let outcome = decide(&cfg(), None, || false, |_| unreachable!("looked up"));
        let message = outcome.unwrap_err().to_string();
        assert!(
            message.contains("not available or not signed in"),
            "{message}"
        );
    }

    #[test]
    fn a_failed_lookup_and_a_missing_login_say_the_same() {
        let failed = decide(&cfg(), None, || true, |_| anyhow::bail!("op failed"));
        let missing = decide_with(&cfg(), Vec::new());
        assert_eq!(
            failed.unwrap_err().to_string(),
            missing.unwrap_err().to_string()
        );
    }

    #[test]
    fn a_named_cookie_source_is_refused_but_the_default_and_none_are_not() {
        let refused = |cookies: &str| {
            let mut cfg = cfg();
            cfg.cookies = cookies.to_owned();
            decide(
                &cfg,
                None,
                || unreachable!("op was asked"),
                |_| unreachable!("op was asked"),
            )
            .unwrap_err()
            .to_string()
        };
        for browser in ["brave", "chrome", "firefox"] {
            let message = refused(browser);
            assert!(
                message.contains("--cookies cannot be combined"),
                "{message}"
            );
            assert!(message.contains("--1password"), "{message}");
        }
        for fine in ["auto", "none"] {
            let mut cfg = cfg();
            cfg.cookies = fine.to_owned();
            assert!(local_refusal(&cfg, None).is_none(), "{fine}");
        }
    }

    #[test]
    fn two_matching_logins_are_refused() {
        let both = vec![login("https://192.0.2.1"), login("https://192.0.2.1:443")];
        let message = decide_with(&cfg(), both).unwrap_err().to_string();
        assert!(message.contains("more than one login matches"), "{message}");
    }

    #[test]
    fn a_username_with_a_colon_or_a_control_character_is_not_usable() {
        assert!(usable_field("ada", true));
        assert!(!usable_field("ada:x", true));
        assert!(usable_field("a:b", false));
        assert!(!usable_field("a\tb", false));
        assert!(!usable_field("", false));
    }
}
